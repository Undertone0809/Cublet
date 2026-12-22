//! Read-only, bounded Mac disk inventory. Byte totals use allocated filesystem blocks.
use serde::{Deserialize, Serialize};
mod cache_codec;
mod compact_tree;
pub(crate) use compact_tree::resident_directory_hints;
mod fsevents;
#[cfg(test)]
use cache_codec::decode_cache_bytes;
mod descriptors;
use descriptors::{OpenSlot, ScanBudget};
pub(crate) mod history;
mod incremental;
pub(crate) mod plist;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
#[cfg(target_os = "macos")]
use std::os::darwin::fs::MetadataExt as DarwinMetadataExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_ISSUES: usize = 100;
const MAX_LARGE_FILES: usize = 100;
const FILE_BATCH_SIZE: usize = scan_parameter(option_env!("MSM_BENCH_BATCH"), 2048, 32, 2048);
#[cfg(target_os = "macos")]
const BULK_BUFFER_BYTES: usize = scan_parameter(
    option_env!("MSM_BENCH_BULK_BYTES"),
    16 * 1024,
    8192,
    128 * 1024,
);
const PUBLISH_MS: usize = scan_parameter(option_env!("MSM_BENCH_PUBLISH"), 80, 40, 400);
const QUEUED_JOBS: usize = 24;
const MAX_DIRECTORY_HANDLES: usize = 64;
const SHARE_DEPTH: usize = 4;
const INVENTORY_BATCH: usize = 256;
const LEGACY_CACHE_VERSION: u32 = 3;
const CACHE_VERSION: u32 = 4;
const MAX_SNAPSHOT_ROOTS: usize = 8;
const INDEX_POLICY_VERSION: u32 = 2;
#[cfg(test)]
const MAX_INDEX_DIRECTORIES: usize = 100_000;
const RESERVED_DIRECT_DIRECTORIES: usize = 10_000;
const RESERVED_SHALLOW_DIRECTORIES: usize = 20_000;
const RESERVED_DIRECT_INDEX_BYTES: usize = 8 * 1024 * 1024;
const RESERVED_SHALLOW_INDEX_BYTES: usize = 8 * 1024 * 1024;
const MAX_DIRECTORY_PAGE: usize = 500;
// Per-snapshot CUBC decoder/encoder safety ceiling (256 MiB); total shared
// disk cache admission follows the configured cache limit below (up to 1024 MiB).
const MAX_CACHE_FILE_BYTES: u64 = 256 * MIB;
const DEFAULT_CACHE_LIMIT_MIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const CACHE_APP_DIRECTORY: &str = "com.zeeland.codex-storage-manager";
#[cfg(test)]
const MAX_CACHE_FILES: usize = 128;
const MAX_RESIDENT_RUNS: usize = 4;
const MAX_SHALLOW_DIRECTORY_ROWS: usize = 1024;
const MAX_SHALLOW_BYTES: usize = 1024 * 1024;
const MAX_TREEMAP_ROWS: usize = 256;
const MAX_TREEMAP_BYTES: usize = 256 * 1024;
const MAX_APPLICATIONS: usize = 512;
const MAX_COMPARISON_SCOPES: usize = 8;
const MAX_COMPARISON_MEMORY_BYTES: usize = 4 * 1024 * 1024;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(7);
const EARLY_DIRECTORY_ROWS: usize = scan_parameter(option_env!("MSM_BENCH_EARLY_ROWS"), 16, 1, 32);
const EARLY_DIRECTORY_MS: usize = scan_parameter(option_env!("MSM_BENCH_EARLY_MS"), 4, 1, 200);
// Build-time overrides let the fixture runner evaluate policies without adding
// an RPC knob or changing an installed app's policy at runtime.
const fn scan_parameter(value: Option<&str>, fallback: usize, min: usize, max: usize) -> usize {
    if !cfg!(any(test, feature = "benchmark")) {
        return fallback;
    }
    let Some(value) = value else { return fallback };
    let digits = value.as_bytes();
    let mut index = 0;
    let mut result = 0;
    while index < digits.len() {
        let digit = digits[index];
        if digit < b'0' || digit > b'9' {
            return fallback;
        }
        result = result * 10 + (digit - b'0') as usize;
        if result > max {
            return fallback;
        }
        index += 1;
    }
    if result < min {
        fallback
    } else {
        result
    }
}

fn scan_workers() -> usize {
    let available = std::thread::available_parallelism().map_or(4, |n| n.get());
    #[cfg(target_os = "macos")]
    let cap = {
        // /Applications release sweep (M4 Pro), three isolated runs per
        // setting: 4=3.124s, 6=2.519s, 8=2.458s. ScanBudget also caps the
        // actual pool against the process descriptor allowance.
        let mut cores = 0u32;
        let mut size = std::mem::size_of_val(&cores);
        // SAFETY: the output is a writable u32 with its exact size, and the
        // NUL-terminated sysctl name has static lifetime. No value is set.
        let rc = unsafe {
            libc::sysctlbyname(
                c"hw.perflevel0.physicalcpu".as_ptr(),
                (&mut cores as *mut u32).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && cores > 0 && size == std::mem::size_of::<u32>() {
            (cores as usize).clamp(4, 8)
        } else {
            available.min(8)
        }
    };
    #[cfg(not(target_os = "macos"))]
    let cap = 4;
    let workers = available.min(cap).max(1);
    let workers = scan_parameter(option_env!("MSM_BENCH_WORKERS"), workers, 1, 8);
    #[cfg(any(test, feature = "benchmark"))]
    if let Ok(override_value) = std::env::var("MSM_BENCH_WORKERS") {
        return scan_parameter(Some(&override_value), workers, 1, 8);
    }
    workers
}

type DirectoryIndex = HashMap<String, DiskEntry>;

/// Resident-only navigation. Persistence, admission and checkpoint formats use
/// the directory rows, not this derived index.
#[derive(Default)]
struct ResidentDirectoryIndex {
    rows: Arc<DirectoryIndex>,
    adjacency: OnceLock<ParentAdjacency>,
}
#[derive(Default)]
struct ParentAdjacency {
    children_by_parent: HashMap<String, Vec<String>>,
    noncanonical_keys: usize,
}
impl From<DirectoryIndex> for ResidentDirectoryIndex {
    fn from(rows: DirectoryIndex) -> Self {
        Self {
            rows: Arc::new(rows),
            adjacency: OnceLock::new(),
        }
    }
}
impl std::ops::Deref for ResidentDirectoryIndex {
    type Target = DirectoryIndex;
    fn deref(&self) -> &DirectoryIndex {
        &self.rows
    }
}
#[cfg(test)]
impl std::ops::DerefMut for ResidentDirectoryIndex {
    fn deref_mut(&mut self) -> &mut DirectoryIndex {
        self.adjacency.take();
        Arc::make_mut(&mut self.rows)
    }
}
impl ResidentDirectoryIndex {
    fn adjacency(&self) -> &ParentAdjacency {
        self.adjacency.get_or_init(|| {
            let mut adjacency = ParentAdjacency::default();
            for (path, row) in self.rows.iter() {
                adjacency.noncanonical_keys += usize::from(path != &row.path);
                adjacency.add(path, &row.parent_path);
            }
            adjacency
        })
    }

    fn insert(&mut self, path: String, row: DiskEntry) {
        if let Some(adjacency) = self.adjacency.get_mut() {
            let old_row = self.rows.get(&path);
            adjacency.noncanonical_keys -= usize::from(old_row.is_some_and(|old| path != old.path));
            adjacency.noncanonical_keys += usize::from(path != row.path);
            match old_row {
                Some(old) if old.parent_path == row.parent_path => {}
                old => {
                    if let Some(siblings) =
                        old.and_then(|old| adjacency.children_by_parent.get_mut(&old.parent_path))
                    {
                        if let Some(position) = siblings.iter().position(|key| key == &path) {
                            siblings.swap_remove(position);
                        }
                    }
                    adjacency.add(&path, &row.parent_path);
                }
            }
        }
        Arc::make_mut(&mut self.rows).insert(path, row);
    }

    fn extend(&mut self, rows: impl IntoIterator<Item = (String, DiskEntry)>) {
        for (path, row) in rows {
            self.insert(path, row);
        }
    }

    fn children(&self, parent: &str) -> impl Iterator<Item = &DiskEntry> {
        self.adjacency()
            .children_by_parent
            .get(parent)
            .into_iter()
            .flatten()
            .filter_map(|path| self.rows.get(path))
    }
}

impl ParentAdjacency {
    fn add(&mut self, path: &str, parent: &str) {
        if let Some(siblings) = self.children_by_parent.get_mut(parent) {
            siblings.push(path.to_owned());
        } else {
            self.children_by_parent
                .insert(parent.to_owned(), vec![path.to_owned()]);
        }
    }
}

/// Historical file identities have an independent allowance: ordinary files
/// must never displace directory summaries. Counters, including zero attributed
/// hardlink paths and symlinks, let comparison prove a whole direct file layer.
#[derive(Clone, Default, Serialize, Deserialize)]
struct FileDetails {
    rows: HashMap<String, (u64, u64)>,
    #[serde(skip)]
    bytes: usize,
}
impl FileDetails {
    fn limits(limit_mib: u64) -> (usize, usize) {
        match limit_mib {
            64 => (25_000, 4 * MIB as usize),
            256 => (50_000, 8 * MIB as usize),
            // 512 MiB and 1024 MiB share the top per-snapshot row cap so
            // snapshots stay compact and CUBC-compatible across releases.
            _ => (100_000, 16 * MIB as usize),
        }
    }

    fn cost(path: &Path) -> usize {
        192 + path.as_os_str().len().saturating_mul(3)
    }

    fn retain(&mut self, path: &Path, bytes: u64, logical: u64, limit_mib: u64) -> bool {
        let (max_rows, max_bytes) = Self::limits(limit_mib);
        let cost = Self::cost(path);
        if self.rows.len() < max_rows && cost <= max_bytes.saturating_sub(self.bytes) {
            self.rows.insert(string(path), (bytes, logical));
            self.bytes += cost;
            true
        } else {
            false
        }
    }

    // Recompute admission after a cold load (bytes is skipped in CUBC) or
    // policy change, retaining the already allocated keys and table in place.
    fn retain_unchanged(&mut self, limit_mib: u64, invalid: impl Fn(&Path) -> bool) {
        let (max_rows, max_bytes) = Self::limits(limit_mib);
        self.bytes = 0;
        let mut count = 0;
        self.rows.retain(|name, _| {
            let path = Path::new(name);
            let cost = Self::cost(path);
            if count >= max_rows || cost > max_bytes.saturating_sub(self.bytes) || invalid(path) {
                return false;
            }
            self.bytes += cost;
            count += 1;
            true
        });
    }
}
fn record_file_detail(run: &Run, progress: &mut Progress, path: &Path, bytes: u64, logical: u64) {
    if run.file_details_full.load(Ordering::Relaxed) {
        return;
    }
    progress.file_detail_bytes += 64 + path.as_os_str().len();
    progress
        .file_details
        .push((path.to_path_buf(), bytes, logical));
    if progress.file_details.len() >= 256 || progress.file_detail_bytes >= 64 * 1024 {
        flush_file_details(run, progress);
    }
}
fn flush_file_details(run: &Run, progress: &mut Progress) {
    if !progress.file_details.is_empty() && !run.file_details_full.load(Ordering::Relaxed) {
        if let Ok(mut details) = run.file_details.lock() {
            for (path, bytes, logical) in progress.file_details.drain(..) {
                if !details.retain(&path, bytes, logical, run.file_detail_limit_mib) {
                    run.file_details_full.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
    }
    progress.file_details.clear();
    progress.file_detail_bytes = 0;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskCapacity {
    pub path: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskRoot {
    pub path: String,
    pub label: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskOverview {
    pub capacity: DiskCapacity,
    pub default_roots: Vec<DiskRoot>,
    pub scope_note: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskEntry {
    pub path: String,
    pub name: String,
    pub parent_path: String,
    pub kind: String,
    pub allocated_bytes: u64,
    pub logical_bytes: u64,
    pub file_count: u64,
    pub directory_count: u64,
    pub complete: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskApplication {
    pub path: String,
    pub name: String,
    pub bundle_id: Option<String>,
    pub bundle_bytes: u64,
    pub support_bytes: u64,
    pub associated_paths: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskIssue {
    pub path: String,
    pub kind: String,
    pub message: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskScan {
    pub scan_id: String,
    pub status: String,
    pub roots: Vec<String>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub elapsed_ms: u64,
    pub scanned_files: u64,
    pub scanned_directories: u64,
    pub allocated_bytes: u64,
    pub logical_bytes: u64,
    pub current_path: String,
    pub entries: Vec<DiskEntry>,
    /// Optional display-only partitions; never a complete file inventory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub treemap_entries: Vec<DiskEntry>,
    pub applications: Vec<DiskApplication>,
    #[serde(default)]
    pub application_copies_truncated: bool,
    #[serde(default)]
    application_inventory_complete: bool,
    pub issues: Vec<DiskIssue>,
    pub issue_count: u64,
    pub cache_hit: bool,
    pub cache_age_ms: u64,
    /// False for a running/cancelled scan, or any unreadable/excluded subtree.
    pub coverage_complete: bool,
    pub scope_note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_roots: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_path: Option<String>,
    /// Whether the selected layer contains summaries for every measured direct
    /// child directory. This does not describe deeper index or scan coverage.
    #[serde(default)]
    pub view_detail_complete: bool,
    /// Missing in older v3 caches; scope inspection may upgrade those once.
    #[serde(default)]
    pub index_policy_version: u32,
    /// Origin of an explicit single-directory inspection; polling retains it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_scan_id: Option<String>,
    #[serde(default = "full_scan_method")]
    pub scan_method: String,
    #[serde(default = "verified_freshness")]
    pub freshness: String,
    /// A verified measurement that could not become the saved history endpoint.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_save_failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}
fn full_scan_method() -> String {
    "full".into()
}
fn verified_freshness() -> String {
    "verified".into()
}
fn reusable_snapshot(snapshot: &DiskScan) -> bool {
    snapshot.status == "complete" && !matches!(snapshot.freshness.as_str(), "partial" | "updating")
}

#[derive(Clone, Copy)]
struct CachePolicy {
    index_rows: usize,
    index_bytes: usize,
}
fn cache_policy(limit_mib: u64) -> CachePolicy {
    match limit_mib {
        64 => CachePolicy {
            index_rows: 50_000,
            index_bytes: 24 * MIB as usize,
        },
        256 => CachePolicy {
            index_rows: 150_000,
            index_bytes: 48 * MIB as usize,
        },
        // 512 MiB and 1024 MiB share the per-snapshot CUBC index cap so
        // snapshots stay fast and compatible while 1024 MiB expands total
        // shared disk headroom for CUBT trees and retained growth history.
        _ => CachePolicy {
            index_rows: 300_000,
            index_bytes: 96 * MIB as usize,
        },
    }
}
/// Additive, disjoint partitions of archived allocated-byte changes.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskScanComparisonEntry {
    pub path: String,
    pub name: String,
    pub parent_path: String,
    pub kind: String,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub growth_bytes: u64,
    pub reduction_bytes: u64,
    pub net_bytes: i64,
    pub detail_limited: bool,
}
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskScanComparison {
    pub status: String,
    /// The displayed pair is complete, while a newer scan is still measuring.
    pub refreshing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_started_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_updated_at_ms: Option<u64>,
    pub current_started_at_ms: u64,
    pub current_updated_at_ms: u64,
    pub roots: Vec<String>,
    pub entries: Vec<DiskScanComparisonEntry>,
    // Keep MCP growth leaders independent of the mixed desktop/RPC page.
    #[serde(skip)]
    pub(crate) growth_leaders: Vec<DiskScanComparisonEntry>,
    pub growth_bytes: u64,
    pub reduction_bytes: u64,
    pub net_bytes: i64,
    pub limited: bool,
}
/// A current-layer listing is separate from snapshot attribution. Missing sizes
/// mean unmeasured/excluded, never a measured empty directory.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskDirectoryItem {
    pub path: String,
    pub name: String,
    pub parent_path: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allocated_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logical_bytes: Option<u64>,
    pub measurement: String,
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hard_link_identity: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskDirectoryPage {
    pub scan_id: String,
    pub path: String,
    pub source_updated_at_ms: u64,
    pub listed_at_ms: u64,
    pub entries: Vec<DiskDirectoryItem>,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_after_path: Option<String>,
    pub issues: Vec<DiskIssue>,
    pub scope_note: String,
}
#[derive(Default)]
struct IndexAllowance {
    rows: usize,
    bytes: usize,
}
impl IndexAllowance {
    fn retain(&mut self, cost: usize, max_rows: usize, max_bytes: usize) -> bool {
        if self.rows >= max_rows || cost > max_bytes.saturating_sub(self.bytes) {
            return false;
        }
        self.rows += 1;
        self.bytes += cost;
        true
    }
}
struct IndexBudget {
    general: IndexAllowance,
    shallow: IndexAllowance,
    direct: IndexAllowance,
    policy: CachePolicy,
}
impl Default for IndexBudget {
    fn default() -> Self {
        Self {
            general: IndexAllowance::default(),
            shallow: IndexAllowance::default(),
            direct: IndexAllowance::default(),
            policy: cache_policy(configured_cache_limit()),
        }
    }
}
impl IndexBudget {
    fn retain(&mut self, path: &Path, root: &Path, root_is_home: bool) -> bool {
        // The key and displayed row store the path twice, plus name/parent.
        // Cap estimated resident bytes as well as count for very long paths.
        let cost = 192 + path.as_os_str().len().saturating_mul(3);
        let depth = path
            .strip_prefix(root)
            .map(|p| p.components().count())
            .unwrap_or(usize::MAX);
        if depth <= 1
            && self.direct.retain(
                cost,
                RESERVED_DIRECT_DIRECTORIES,
                RESERVED_DIRECT_INDEX_BYTES,
            )
        {
            return true;
        }
        if (depth <= 2 || shallow_directory(path, root, root_is_home))
            && self.shallow.retain(
                cost,
                RESERVED_SHALLOW_DIRECTORIES,
                RESERVED_SHALLOW_INDEX_BYTES,
            )
        {
            return true;
        }
        self.general.retain(
            cost,
            self.policy.index_rows - RESERVED_DIRECT_DIRECTORIES - RESERVED_SHALLOW_DIRECTORIES,
            self.policy.index_bytes - RESERVED_DIRECT_INDEX_BYTES - RESERVED_SHALLOW_INDEX_BYTES,
        )
    }
}
struct Run {
    allow_protected: bool,
    snapshot: Mutex<DiskScan>,
    cancelled: AtomicBool,
    measurement_gap: AtomicBool,
    index: Mutex<ResidentDirectoryIndex>,
    lazy_index: OnceLock<LazyResidentIndex>,
    file_details: Mutex<FileDetails>,
    file_details_full: AtomicBool,
    file_detail_limit_mib: u64,
    index_complete: AtomicBool,
    index_budget: Mutex<IndexBudget>,
    index_limited: AtomicBool,
    shallow_limited: AtomicBool,
    finalization: Mutex<()>,
    finalized: AtomicBool,
    managed: bool,
    compact: compact_tree::State,
    recorder: Mutex<Option<incremental::Recorder>>,
}
impl Run {
    fn visible_to_foreground(&self) -> bool {
        self.compact.background.is_none() || self.finalized.load(Ordering::Acquire)
    }
}
struct LazyResidentIndex {
    locator: cache_codec::IndexLocator,
    state: Mutex<LazyIndexState>,
}
impl LazyResidentIndex {
    fn new(locator: cache_codec::IndexLocator) -> Self {
        Self {
            locator,
            state: Mutex::new(LazyIndexState::Pending),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LazyIndexState {
    Pending,
    Loaded,
    Invalid,
}

fn ensure_resident_index(run: &Run) -> bool {
    ensure_resident_index_with_storage(run, || cache_storage_lock().lock())
}

fn ensure_resident_index_with_storage(
    run: &Run,
    lock_storage: impl FnOnce() -> Result<CacheStorageGuard<'static>, String>,
) -> bool {
    let Some(lazy) = run.lazy_index.get() else {
        return true;
    };
    let Ok(state) = lazy.state.lock() else {
        return false;
    };
    match *state {
        LazyIndexState::Loaded => return true,
        LazyIndexState::Invalid => return false,
        LazyIndexState::Pending => {}
    }
    drop(state);
    let Ok(storage) = lock_storage() else {
        // Another process may be publishing a snapshot. A failure to acquire
        // storage says nothing about the locator and must not settle it.
        return lazy
            .state
            .lock()
            .is_ok_and(|state| *state == LazyIndexState::Loaded);
    };
    // Storage precedes state when both are held. A concurrent caller may
    // have settled the locator while we were acquiring storage.
    let Ok(mut state) = lazy.state.lock() else {
        return false;
    };
    match *state {
        LazyIndexState::Loaded => return true,
        LazyIndexState::Invalid => return false,
        LazyIndexState::Pending => {}
    }
    let rows = lazy.locator.read();
    drop(storage);
    let Some(rows) = rows else {
        // Eviction, a different generation, or an unreadable payload is final
        // once storage is locked. Never load another generation into this run.
        *state = LazyIndexState::Invalid;
        return false;
    };
    let Ok(mut index) = run.index.lock() else {
        *state = LazyIndexState::Invalid;
        return false;
    };
    *index = rows.into();
    *state = LazyIndexState::Loaded;
    true
}
#[derive(Clone)]
struct CachedComparison {
    scan_id: String,
    scope: Option<String>,
    result: DiskScanComparison,
    bytes: usize,
    key: String,
    generation: Option<ComparisonGeneration>,
}
#[derive(Clone, PartialEq, Eq)]
struct ComparisonGeneration {
    current_path: PathBuf,
    baseline_path: PathBuf,
    current: (u64, u64, u64, SystemTime),
    previous: (u64, u64, u64, SystemTime),
}
#[cfg(test)]
fn comparison_generation(key: &str) -> Option<ComparisonGeneration> {
    comparison_generation_at(cache_file(key)?, previous_cache_file(key)?)
}
fn comparison_generation_at(
    current_path: PathBuf,
    baseline_path: PathBuf,
) -> Option<ComparisonGeneration> {
    let stamp = |path: PathBuf| {
        let metadata = fs::symlink_metadata(path).ok()?;
        #[cfg(unix)]
        let identity = (metadata.dev(), metadata.ino(), UNIX_EPOCH);
        #[cfg(not(unix))]
        let identity = (0, 0, metadata.modified().ok()?);
        // Access recency changes mtime. Atomic archive replacement changes inode
        // identity, so reading another scope must not invalidate existing scopes.
        metadata.file_type().is_file().then_some((
            identity.0,
            identity.1,
            metadata.len(),
            identity.2,
        ))
    };
    Some(ComparisonGeneration {
        current: stamp(current_path.clone())?,
        previous: stamp(baseline_path.clone())?,
        current_path,
        baseline_path,
    })
}
#[derive(Default)]
struct Registry {
    shutting_down: bool,
    runs: HashMap<String, Arc<Run>>,
    active: Option<String>,
    focused: Option<String>,
    reopen_sequence: usize,
    pending_reopen: Option<String>,
    cached: HashMap<String, Cache>,
    comparisons: VecDeque<CachedComparison>,
}
impl Registry {
    // Keep the last published tree while its replacement is running, even
    // when the watch is unavailable, invalidated or switching scopes. Cache
    // lookups during that interval must respect the same pin as scan startup.
    fn reserve_run_slot(
        &mut self,
        displayed: Option<&str>,
        replacement: Option<(&[String], bool)>,
    ) -> Result<(), String> {
        if self.runs.len() < MAX_RESIDENT_RUNS {
            return Ok(());
        }
        let active_scope = self
            .active
            .as_ref()
            .and_then(|id| self.runs.get(id))
            .and_then(|run| {
                let s = run.snapshot.lock().ok()?;
                Some((s.roots.clone(), run.allow_protected))
            });
        let scope = active_scope
            .as_ref()
            .map(|(roots, protected)| (roots.as_slice(), *protected))
            .or(replacement);
        let prior = scope.and_then(|(roots, protected)| {
            self.runs
                .iter()
                .filter_map(|(id, run)| {
                    if run.allow_protected != protected
                        || !run.finalized.load(Ordering::Acquire)
                        || !run.compact.has_tree()
                    {
                        return None;
                    }
                    let s = run.snapshot.lock().ok()?;
                    (s.roots == roots && reusable_snapshot(&s) && !s.history_save_failed)
                        .then_some(((s.updated_at_ms, s.started_at_ms), id.clone()))
                })
                .max()
                .map(|(_, id)| id)
        });
        // Preserve the active watch across a scope switch when the new scope
        // has no resident predecessor of its own.
        let prior = prior.or_else(|| {
            self.runs
                .keys()
                .find(|id| compact_tree::still_watching(id))
                .cloned()
        });
        let keep = [
            self.active.as_deref(),
            self.focused.as_deref(),
            self.pending_reopen.as_deref(),
            displayed,
            prior.as_deref(),
        ];
        self.runs.retain(|id, _| keep.contains(&Some(id.as_str())));
        if self.runs.len() >= MAX_RESIDENT_RUNS {
            return Err("Disk scan registry is busy with active and displayed scans".into());
        }
        Ok(())
    }

    fn begin_shutdown(&mut self) -> Vec<Arc<Run>> {
        self.shutting_down = true;
        [self.active.as_ref(), self.focused.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(|id| self.runs.get(id).cloned())
            .collect()
    }

    // For ordinary cache reads prefer unsaved live updates. For patching,
    // also reuse a complete resident generation without touching the CUBC.
    fn live_snapshot(
        &self,
        roots: &[PathBuf],
        protected: bool,
        for_patch: bool,
    ) -> Option<DiskScan> {
        self.runs
            .values()
            .filter(|r| {
                r.allow_protected == protected
                    && r.finalized.load(Ordering::Acquire)
                    && (r.compact.memory_only.load(Ordering::Acquire) || (for_patch && r.managed))
                    && (!for_patch || r.compact.has_tree())
            })
            .filter_map(|r| r.snapshot.lock().ok())
            .filter(|s| {
                reusable_snapshot(s)
                    && !s.history_save_failed
                    && s.roots
                        .iter()
                        .map(Path::new)
                        .eq(roots.iter().map(PathBuf::as_path))
            })
            .max_by_key(|s| (s.updated_at_ms, s.started_at_ms))
            .map(|s| s.clone())
    }
}
static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
static CACHE_STORAGE: OnceLock<CacheStorage> = OnceLock::new();
const CATALOG_RESERVE_BYTES: u64 = 512 * 1024;
struct CacheStorage(Mutex<()>);
struct CacheStorageGuard<'a> {
    _lock: Option<std::sync::MutexGuard<'a, ()>>,
    _process_lock: Option<fs::File>,
}
thread_local! { static CACHE_STORAGE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
impl CacheStorage {
    fn lock(&self) -> Result<CacheStorageGuard<'_>, String> {
        let nested = CACHE_STORAGE_DEPTH.with(|depth| depth.get() > 0);
        let lock = if nested {
            None
        } else {
            Some(
                self.0
                    .lock()
                    .map_err(|_| "Disk cache storage unavailable")?,
            )
        };
        let process_lock = if nested { None } else { cache_process_lock()? };
        CACHE_STORAGE_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Ok(CacheStorageGuard {
            _lock: lock,
            _process_lock: process_lock,
        })
    }
}
impl Drop for CacheStorageGuard<'_> {
    fn drop(&mut self) {
        CACHE_STORAGE_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}
fn cache_storage_lock() -> &'static CacheStorage {
    CACHE_STORAGE.get_or_init(|| CacheStorage(Mutex::new(())))
}
// Both the desktop and MCP must participate. Old desktop binaries only have
// the in-process mutex, so MCP uses its own namespace unless sharing is opted in.
static AGENT_CACHE: OnceLock<bool> = OnceLock::new();
pub fn configure_agent_cache(shared: bool) -> Result<(), String> {
    AGENT_CACHE
        .set(!shared)
        .map_err(|_| "Agent cache is already configured".into())
}
fn cache_process_lock() -> Result<Option<fs::File>, String> {
    let Some(directory) = cache_directory() else {
        return Ok(None);
    };
    cache_process_lock_at(&directory, false)
}
pub(crate) fn cache_process_lock_at(
    directory: &Path,
    read_only: bool,
) -> Result<Option<fs::File>, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    if !read_only {
        fs::create_dir_all(directory).map_err(|e| e.to_string())?;
    }
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(!read_only)
        .create(!read_only)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("storage.lock"))
    {
        Ok(file) => file,
        Err(error) if read_only && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err("Invalid cache lock file".into());
    }
    let mode = if read_only {
        libc::LOCK_SH
    } else {
        libc::LOCK_EX
    };
    let started = Instant::now();
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } == 0 {
            return Ok(Some(file));
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock {
            return Err(error.to_string());
        }
        if started.elapsed() >= Duration::from_secs(3) {
            return Err("Cache storage is busy in another process; retry later".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
// An audit lease covers traversal AND final publication. Storage locks alone
// cannot stop an older process from publishing after a newer scan has finished.
// Local broad/focused workers share one lease; each keeps it alive until done.
fn cache_audit_lease() -> Result<Option<Arc<fs::File>>, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    static LEASES: OnceLock<Mutex<HashMap<PathBuf, std::sync::Weak<fs::File>>>> = OnceLock::new();
    let Some(directory) = cache_directory() else {
        return Ok(None);
    };
    let mut leases = LEASES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| "Audit lease unavailable")?;
    if let Some(file) = leases.get(&directory).and_then(std::sync::Weak::upgrade) {
        return Ok(Some(file));
    }
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("audit.lock"))
        .map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err("Invalid audit lease file".into());
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("Another process is auditing this cache namespace; use its completed baseline or retry later".into());
    }
    let file = Arc::new(file);
    leases.retain(|_, file| file.strong_count() > 0);
    leases.insert(directory, Arc::downgrade(&file));
    Ok(Some(file))
}
/// Hold on the cleanup worker across mutation so another cooperating sidecar
/// cannot publish an audit taken halfway through this operation.
pub fn agent_cleanup_audit_lease() -> Result<Option<Arc<fs::File>>, String> {
    cache_audit_lease()
}
fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
fn scope_note() -> String {
    "Capacity covers the filesystem; analysis covers only the listed roots. Allocated bytes are filesystem blocks, exclude skipped cloud placeholders and unreadable paths, and may differ from APFS physical usage because of clones, compression and snapshots. Directory rows are summaries; file rows are only the source scan's largest-file samples. App attribution includes only exact associated directory names and is partial.".into()
}
#[cfg(not(test))]
fn home() -> Result<PathBuf, String> {
    dirs::home_dir().ok_or_else(|| "Cannot locate home directory".into())
}
#[cfg(test)]
fn home() -> Result<PathBuf, String> {
    static FIXTURE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    // The MCP fixture runs a test subprocess with its own home and temp root.
    if let Some(home) = dirs::home_dir().filter(|path| path.starts_with(std::env::temp_dir())) {
        return Ok(home);
    }
    // Scoped audit tests need a real, approved Home descendant. Use a private
    // scratch home instead of creating or scanning fixtures in the user's Home.
    // macOS's canonical temp directory is under /private, which basic mode
    // intentionally excludes even for the account's own files.
    FIXTURE
        .get_or_init(|| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join(format!("macdisk-test-home-{}", std::process::id()));
            fs::create_dir_all(&path).map_err(|e| e.to_string())?;
            fs::canonicalize(path).map_err(|e| e.to_string())
        })
        .clone()
}
fn default_roots() -> Result<Vec<PathBuf>, String> {
    let mut roots = vec![home()?];
    if Path::new("/Applications").is_dir() {
        roots.push(PathBuf::from("/Applications"));
    }
    Ok(roots)
}
pub fn disk_overview() -> Result<DiskOverview, String> {
    let home = home()?;
    let (total, available) = filesystem_capacity(&home)?;
    Ok(DiskOverview {
        capacity: DiskCapacity {
            path: string(&home),
            total_bytes: total,
            available_bytes: available,
            used_bytes: total.saturating_sub(available),
        },
        default_roots: default_roots()?
            .into_iter()
            .map(|p| DiskRoot {
                label: if p == home {
                    "Home".into()
                } else {
                    "Applications".into()
                },
                path: string(&p),
            })
            .collect(),
        scope_note: scope_note(),
    })
}
#[cfg(unix)]
pub(crate) fn filesystem_capacity(path: &Path) -> Result<(u64, u64), String> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "Invalid filesystem capacity path")?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(format!(
            "Cannot read filesystem capacity: {}",
            std::io::Error::last_os_error()
        ));
    }
    let stat = unsafe { stat.assume_init() };
    let fragment = stat.f_frsize as u64;
    Ok((
        (stat.f_blocks as u64).saturating_mul(fragment),
        (stat.f_bavail as u64).saturating_mul(fragment),
    ))
}
#[cfg(not(unix))]
pub(crate) fn filesystem_capacity(path: &Path) -> Result<(u64, u64), String> {
    // df is a constant-time filesystem statistics query, never a tree walk.
    let output = crate::processes::bounded_output(
        Command::new("/bin/df").arg("-kP").arg(path),
        Duration::from_secs(3),
    )
    .map_err(|e| format!("Cannot read filesystem capacity: {e}"))?;
    if !output.status.success() {
        return Err("Filesystem capacity query failed".into());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let fields: Vec<&str> = text
        .lines()
        .last()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    if fields.len() < 4 {
        return Err("Unrecognized filesystem capacity response".into());
    }
    let number = |index: usize| -> Result<u64, String> {
        fields[index]
            .parse::<u64>()
            .map(|n| n.saturating_mul(1024))
            .map_err(|_| "Invalid filesystem capacity".into())
    };
    Ok((number(1)?, number(3)?))
}
#[cfg(test)]
fn validated_roots(path: Option<String>) -> Result<Vec<PathBuf>, String> {
    validated_roots_with_options(path, false)
}

// Pure lexical policy: never test protected locations to discover their permission.
// Deliberately exclude whole Library/media trees in basic mode, since individual
// app containers and privacy-controlled resources vary between macOS releases.
const PROTECTED_ROOT_COMPONENTS: &[&str] =
    &["library", "private", "volumes", "network", "system", "dev"];
const PROTECTED_HOME_COMPONENTS: &[&str] = &[
    "desktop",
    "documents",
    "downloads",
    "library",
    "pictures",
    "music",
    "movies",
    ".trash",
];
fn protected_path_with_home(path: &Path, user_home: &Path) -> bool {
    let parts = |p: &Path| {
        p.components()
            .filter_map(|c| match c {
                std::path::Component::Normal(v) => Some(v.to_string_lossy().to_lowercase()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let mut parts = parts(path);
    if parts.starts_with(&["system".into(), "volumes".into(), "data".into()]) {
        parts.drain(..3);
    }
    let home_parts = parts_for_home(user_home);
    let starts = |prefix: &[String]| parts.starts_with(prefix);
    if PROTECTED_ROOT_COMPONENTS
        .iter()
        .any(|p| parts.first().is_some_and(|s| s == p))
    {
        return true;
    }
    if parts.first().is_some_and(|p| p == "users") && parts.len() >= 2 && !starts(&home_parts) {
        return true;
    }
    if starts(&home_parts) {
        if let Some(first) = parts.get(home_parts.len()) {
            if PROTECTED_HOME_COMPONENTS.contains(&first.as_str()) {
                return true;
            }
        }
    }
    parts
        .iter()
        .any(|p| p.ends_with(".photoslibrary") || p.ends_with(".photolibrary"))
}
fn parts_for_home(path: &Path) -> Vec<String> {
    let mut parts = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(v) => Some(v.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect::<Vec<_>>();
    if parts.starts_with(&["system".into(), "volumes".into(), "data".into()]) {
        parts.drain(..3);
    }
    parts
}
pub(crate) fn protected_path(path: &Path) -> bool {
    home()
        .map(|h| protected_path_with_home(path, &h))
        .unwrap_or(true)
}
fn scope_excluded(run: &Run, path: &Path) -> bool {
    !run.allow_protected && protected_path(path)
}
const PERMISSION_MESSAGE: &str = "Skipped privacy-protected scope. Enable Full Disk Access in System Settings, then explicitly choose a full scan to include it.";
// Keep the Desktop allowlist unchanged. Only MCP can opt in to these
// additional roots, after the caller has resolved the two system temp aliases.
fn agent_scan_root(path: &Path, allow_protected: bool) -> bool {
    allow_protected
        && AGENT_CACHE.get().is_some()
        && (path == Path::new("/")
            || [
                "/private/tmp",
                "/private/var/folders",
                "/tmp",
                "/var/folders",
                "/System",
                "/usr",
            ]
            .iter()
            .any(|root| path.starts_with(root)))
}
fn validated_roots_with_options(
    path: Option<String>,
    allow_protected: bool,
) -> Result<Vec<PathBuf>, String> {
    let Some(path) = path else {
        return default_roots();
    };
    let input = PathBuf::from(path);
    if !input.is_absolute() {
        return Err("Scan path must be absolute".into());
    }
    if input
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("Scan paths must not contain parent traversal".into());
    }
    // This must precede even symlink_metadata/canonicalize: preflight must not
    // cause the very Documents/Desktop/Downloads prompt it is avoiding.
    if !allow_protected && protected_path(&input) {
        return Err(format!("permission-required: {PERMISSION_MESSAGE}"));
    }
    if excluded(&input) {
        return Err("cloud-excluded: cloud storage is excluded".into());
    }
    // Reject a symlink at any component; canonicalization alone would silently traverse it.
    let mut prefix = PathBuf::new();
    for component in input.components() {
        prefix.push(component);
        let metadata =
            fs::symlink_metadata(&prefix).map_err(|e| format!("Cannot inspect scan path: {e}"))?;
        if metadata.file_type().is_symlink() {
            return Err("Scan paths must not traverse symbolic links".into());
        }
        if placeholder(&metadata) {
            return Err("cloud-excluded: dataless placeholders are excluded".into());
        }
    }
    let canonical =
        fs::canonicalize(&input).map_err(|e| format!("Cannot resolve scan path: {e}"))?;
    let mut allowed = default_roots()?;
    // Scope membership is lexical; canonicalizing the requested input already
    // checks its existence, so do not probe unrelated filesystem roots here.
    allowed.extend([
        PathBuf::from("/Library"),
        PathBuf::from("/System/Volumes/Data"),
    ]);
    if !allowed.iter().any(|root| canonical.starts_with(root))
        && !agent_scan_root(&canonical, allow_protected)
    {
        return Err(
            "Scan path must be inside Home, /Applications, /Library or /System/Volumes/Data".into(),
        );
    }
    if !canonical.is_dir() {
        return Err("Scan path must be a directory".into());
    }
    Ok(vec![canonical])
}
// Cache and snapshot lookups must not touch the selected filesystem path.
pub(crate) fn lexical_roots(
    path: Option<String>,
    allow_protected: bool,
) -> Result<Vec<PathBuf>, String> {
    let Some(path) = path else {
        return default_roots();
    };
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err("Scan path must be absolute".into());
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("Scan paths must not contain parent traversal".into());
    }
    let path: PathBuf = path.components().collect();
    if !allow_protected && protected_path(&path) {
        return Err(format!("permission-required: {PERMISSION_MESSAGE}"));
    }
    if ![
        home()?,
        PathBuf::from("/Applications"),
        PathBuf::from("/Library"),
        PathBuf::from("/System/Volumes/Data"),
    ]
    .iter()
    .any(|r| path.starts_with(r))
        && !agent_scan_root(&path, allow_protected)
    {
        return Err(
            "Scan path must be inside Home, /Applications, /Library or /System/Volumes/Data".into(),
        );
    }
    Ok(vec![path])
}
fn cache_key(roots: &[PathBuf], allow_protected: bool) -> String {
    let roots = roots
        .iter()
        .map(|p| string(p))
        .collect::<Vec<_>>()
        .join("\n");
    format!("protected={allow_protected}\n{roots}")
}
#[cfg(test)]
fn test_cache_root() -> Option<PathBuf> {
    Some(
        fs::canonicalize(std::env::temp_dir())
            .ok()?
            .join(format!("macdisk-cache-tests-{}", std::process::id())),
    )
}
fn cache_directory() -> Option<PathBuf> {
    cache_directory_for(AGENT_CACHE.get() == Some(&true))
}
pub(crate) fn agent_scan_directory() -> Option<PathBuf> {
    cache_directory_for(true)
}
fn cache_directory_for(agent: bool) -> Option<PathBuf> {
    #[cfg(not(test))]
    if agent {
        if let Some(path) = std::env::var_os("CUBLET_AGENT_SCAN_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return Some(path);
        }
    }
    #[cfg(test)]
    let root = test_cache_root();
    #[cfg(all(not(test), not(feature = "benchmark")))]
    let root = debug_cache_root().or_else(dirs::cache_dir);
    #[cfg(all(not(test), feature = "benchmark"))]
    let root = debug_cache_root();
    root.map(|p| {
        p.join(CACHE_APP_DIRECTORY).join(if agent {
            "agent-disk-scans"
        } else {
            "disk-scans"
        })
    })
}
fn cache_limit_path() -> Option<PathBuf> {
    #[cfg(test)]
    let root = test_cache_root();
    #[cfg(all(not(test), not(feature = "benchmark")))]
    let root = debug_cache_root().or_else(dirs::config_dir);
    #[cfg(all(not(test), feature = "benchmark"))]
    let root = debug_cache_root();
    root.map(|p| {
        p.join(CACHE_APP_DIRECTORY)
            .join(if AGENT_CACHE.get() == Some(&true) {
                "agent-disk-cache-limit"
            } else {
                "disk-cache-limit"
            })
    })
}
#[cfg(not(test))]
fn debug_cache_root() -> Option<PathBuf> {
    if cfg!(any(debug_assertions, feature = "benchmark")) {
        return std::env::var_os("MSM_DISK_CACHE_ROOT").map(PathBuf::from);
    }
    None
}
fn cache_file(key: &str) -> Option<PathBuf> {
    // Stable FNV key; the content also validates roots/version before accepting a hit.
    let hash = key.bytes().fold(14695981039346656037u64, |h, b| {
        (h ^ b as u64).wrapping_mul(1099511628211)
    });
    cache_directory().map(|directory| directory.join(format!("{hash:x}.json")))
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskCacheSettings {
    #[serde(rename = "limitMiB")]
    pub limit_mib: u64,
    pub used_bytes: u64,
}
fn supported_cache_limit(limit_mib: u64) -> bool {
    matches!(limit_mib, 64 | 256 | 512 | 1024)
}
fn read_cache_limit(path: &Path) -> u64 {
    use std::io::Read;
    let read = || -> Option<u64> {
        let mut value = String::new();
        open_cache_file(path)?
            .take(33)
            .read_to_string(&mut value)
            .ok()?;
        if value.len() > 32 {
            return None;
        }
        let limit = value.trim().parse().ok()?;
        supported_cache_limit(limit).then_some(limit)
    };
    read().unwrap_or(DEFAULT_CACHE_LIMIT_MIB)
}
fn configured_cache_limit() -> u64 {
    cache_limit_path()
        .as_deref()
        .map(read_cache_limit)
        .unwrap_or(DEFAULT_CACHE_LIMIT_MIB)
}
fn save_cache_limit(path: &Path, limit_mib: u64) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("Missing cache settings directory"))?;
    fs::create_dir_all(parent)?;
    static NEXT_SETTING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT_SETTING.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("{}-{id}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = (|| {
        writeln!(file, "{limit_mib}")?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
pub fn get_disk_cache_settings() -> Result<DiskCacheSettings, String> {
    let _storage = cache_storage_lock().lock()?;
    let directory = cache_directory().ok_or("Cannot locate disk scan cache directory")?;
    let used_bytes = cache_allocated_bytes(
        &cache_files(&directory, false)
            .map_err(|e| format!("Cannot measure disk scan cache: {e}"))?,
    );
    Ok(DiskCacheSettings {
        limit_mib: configured_cache_limit(),
        used_bytes,
    })
}
pub fn set_disk_cache_limit(limit_mib: u64) -> Result<DiskCacheSettings, String> {
    if !supported_cache_limit(limit_mib) {
        return Err("Disk cache limit must be 64, 256, 512 or 1024 MiB".into());
    }
    let _guard = cache_storage_lock()
        .lock()
        .map_err(|_| "Disk cache storage unavailable")?;
    let directory = cache_directory().ok_or("Cannot locate disk scan cache directory")?;
    let settings = cache_limit_path().ok_or("Cannot locate disk cache settings directory")?;
    set_disk_cache_limit_at(&directory, &settings, limit_mib)
}
fn set_disk_cache_limit_at(
    directory: &Path,
    settings: &Path,
    limit_mib: u64,
) -> Result<DiskCacheSettings, String> {
    let used_bytes = trim_cache_directory(
        directory,
        None,
        limit_mib * MIB - CATALOG_RESERVE_BYTES,
        usize::MAX,
    )
    .map_err(|e| format!("Cannot reduce disk scan cache: {e}"))?;
    save_cache_limit(settings, limit_mib)
        .map_err(|e| format!("Cannot save disk cache limit: {e}"))?;
    Ok(DiskCacheSettings {
        limit_mib,
        used_bytes,
    })
}
#[derive(Clone, Serialize, Deserialize)]
struct Cache {
    version: u32,
    key: String,
    snapshot: DiskScan,
    #[serde(default, with = "compact_index")]
    index: DirectoryIndex,
    #[serde(default)]
    index_complete: bool,
    #[serde(default)]
    file_details: FileDetails,
}
// Persist only the source path and counters; display labels and parent paths are derived.
mod compact_index {
    use super::*;
    type Row = (String, u64, u64, u64, u64, bool);
    fn row<'a>(path: &'a str, row: &DiskEntry) -> (&'a str, u64, u64, u64, u64, bool) {
        (
            path,
            row.allocated_bytes,
            row.logical_bytes,
            row.file_count,
            row.directory_count,
            row.complete,
        )
    }
    pub fn serialize<S: serde::Serializer>(
        index: &DirectoryIndex,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut rows = serializer.serialize_seq(Some(index.len()))?;
        for (path, entry) in index {
            rows.serialize_element(&row(path, entry))?;
        }
        rows.end()
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DirectoryIndex, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Rows {
            Compact(Vec<Row>),
            Legacy(DirectoryIndex),
        }
        match Rows::deserialize(deserializer)? {
            Rows::Legacy(index) => Ok(index),
            Rows::Compact(rows) => Ok(rows
                .into_iter()
                .map(|(path, bytes, logical, files, dirs, complete)| {
                    let mut row = new_entry(Path::new(&path), true);
                    row.allocated_bytes = bytes;
                    row.logical_bytes = logical;
                    row.file_count = files;
                    row.directory_count = dirs;
                    row.complete = complete;
                    (path, row)
                })
                .collect()),
        }
    }
}
fn previous_cache_file(key: &str) -> Option<PathBuf> {
    cache_file(key).map(|p| p.with_extension("previous.json"))
}
fn checkpoint_file(key: &str) -> Option<PathBuf> {
    cache_file(key).map(|p| p.with_extension("partial.json"))
}
fn open_cache_file(path: &Path) -> Option<fs::File> {
    let original = fs::symlink_metadata(path).ok()?;
    if !original.file_type().is_file() || original.len() > MAX_CACHE_FILE_BYTES {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "macos")]
        options.custom_flags(0x20000000 | 0x00000004); // O_NOFOLLOW_ANY | O_NONBLOCK
        #[cfg(target_os = "linux")]
        options.custom_flags(0x00020000 | 0x00000800); // O_NOFOLLOW | O_NONBLOCK
    }
    let file = options.open(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.len() > MAX_CACHE_FILE_BYTES {
        return None;
    }
    #[cfg(unix)]
    if original.dev() != opened.dev() || original.ino() != opened.ino() {
        return None;
    }
    Some(file)
}
#[cfg(test)]
fn read_cache_bytes(path: &Path) -> Option<Vec<u8>> {
    // A reader must not pin unlinked cache allocation while an evicting writer
    // reserves those supposedly freed blocks for a successor publication.
    let _storage = cache_storage_lock().lock().ok()?;
    read_locked_cache_bytes(path)
}
// The caller holds the storage lock for the namespace containing this file.
fn read_locked_cache_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = open_cache_file(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_CACHE_FILE_BYTES).then_some(bytes)
}
fn read_cache_at(path: &Path, key: &str, partial: bool) -> Option<Cache> {
    read_cache_view_at(path, key, partial, true)
}
fn read_cache_view_at(path: &Path, key: &str, partial: bool, with_details: bool) -> Option<Cache> {
    // Readers cannot hold an unlinked cache inode while an evicting writer
    // reserves those blocks for a successor publication.
    let mut value = {
        let _storage = cache_storage_lock().lock().ok()?;
        read_locked_cache(path, key, partial, with_details)?
    };
    clean_cached_application_paths(&mut value.snapshot);
    touch_cache(path);
    Some(value)
}
fn clean_cached_application_paths(snapshot: &mut DiskScan) {
    // Older snapshots included these paths in application attribution.
    if let Ok(home) = home() {
        let caches = home.join("Library/Caches");
        for app in &mut snapshot.applications {
            app.associated_paths
                .retain(|path| !Path::new(path).starts_with(&caches));
        }
    }
}
fn read_locked_cache(path: &Path, key: &str, partial: bool, with_details: bool) -> Option<Cache> {
    let mut value = cache_codec::read_cache(path, with_details)?;
    validate_cached_scope(&mut value, key, partial)?;
    Some(value)
}
fn validate_cached_scope(value: &mut Cache, key: &str, partial: bool) -> Option<()> {
    let expected_key = cache_key(
        &value
            .snapshot
            .roots
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>(),
        key.starts_with("protected=true\n"),
    );
    if value.key != key
        || expected_key != key
        || (!partial
            && (value.snapshot.status != "complete"
                || matches!(value.snapshot.freshness.as_str(), "partial" | "updating")))
    {
        return None;
    }
    if partial {
        value.snapshot.status = "cancelled".into();
        value.snapshot.coverage_complete = false;
        value.index_complete = false;
    }
    Some(())
}
#[cfg(test)]
fn read_cache(key: &str) -> Option<Cache> {
    for (path, partial) in [(cache_file(key)?, false), (checkpoint_file(key)?, true)] {
        // Browsing a completed scan uses its directory table. Historical file
        // details are read from the exact archived endpoints by comparison.
        if let Some(value) = read_cache_view_at(&path, key, partial, false) {
            if let Some(directory) = path.parent() {
                let _ = trim_configured_cache(directory, Some(&path));
            }
            return Some(value);
        }
    }
    None
}
struct ReopenedCache {
    value: Cache,
    locator: Option<cache_codec::IndexLocator>,
}
impl From<Cache> for ReopenedCache {
    fn from(value: Cache) -> Self {
        Self {
            value,
            locator: None,
        }
    }
}
fn read_reopened_cache_at(path: &Path, key: &str, partial: bool) -> Option<ReopenedCache> {
    let (mut value, locator) = {
        let _storage = cache_storage_lock().lock().ok()?;
        let (mut value, mut locator) = cache_codec::read_reopen(path)?;
        validate_cached_scope(&mut value, key, partial)?;
        if let Some(locator) = &mut locator {
            let _ = locator.touch();
        } else {
            touch_cache(path);
        }
        (value, locator)
    };
    clean_cached_application_paths(&mut value.snapshot);
    Some(ReopenedCache { value, locator })
}
fn read_reopened_cache(key: &str) -> Option<ReopenedCache> {
    let path = cache_file(key)?;
    let agent = read_reopened_cache_at(&path, key, false);
    if let Some(seed) = desktop_seed(
        key,
        agent.as_ref().map(|c| (path.as_path(), &c.value.snapshot)),
    ) {
        return Some(seed.cache.into());
    }
    let (path, reopened) = if let Some(current) = agent {
        (path, current)
    } else {
        let checkpoint = checkpoint_file(key)?;
        let partial = read_reopened_cache_at(&checkpoint, key, true)?;
        (checkpoint, partial)
    };
    if let Some(directory) = path.parent() {
        let _ = trim_configured_cache(directory, Some(&path));
    }
    Some(reopened)
}

// The agent never touches desktop LRU timestamps, trims desktop storage, or
// leaves a lazy index pointing at a generation that the desktop can rotate.
struct DesktopSeed {
    cache: Cache,
    path: PathBuf,
    _lock: fs::File,
}
fn desktop_seed(key: &str, agent: Option<(&Path, &DiskScan)>) -> Option<DesktopSeed> {
    if AGENT_CACHE.get() != Some(&true) {
        return None;
    }
    let path = cache_directory_for(false)?.join(cache_file(key)?.file_name()?);
    desktop_seed_at(&path, key, agent)
}
fn desktop_seed_at(
    path: &Path,
    key: &str,
    agent: Option<(&Path, &DiskScan)>,
) -> Option<DesktopSeed> {
    let directory = path.parent()?;
    if !fs::symlink_metadata(directory).ok()?.is_dir()
        || !fs::symlink_metadata(path).ok()?.is_file()
    {
        return None;
    }
    let lock = cache_process_lock_at(directory, true).ok()??;
    if let Some((local, snapshot)) = agent {
        // A JSON-only Desktop endpoint cannot displace an existing agent
        // generation. Compare headers before decoding a potentially huge index.
        let has_tree = |file: &Path| {
            fs::symlink_metadata(file.with_extension("tree.cubt")).is_ok_and(|meta| meta.is_file())
        };
        if !has_tree(path) {
            return None;
        }
        if has_tree(local) {
            #[derive(Deserialize)]
            struct Endpoint {
                snapshot: Timestamp,
            }
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Timestamp {
                updated_at_ms: u64,
            }
            let (_, desktop) = cache_codec::read_header::<Endpoint>(path)?;
            if desktop.snapshot.updated_at_ms <= snapshot.updated_at_ms {
                return None;
            }
        }
    }
    let mut cache = read_locked_cache(path, key, false, true)?;
    if cache.snapshot.index_policy_version != INDEX_POLICY_VERSION {
        return None;
    }
    clean_cached_application_paths(&mut cache.snapshot);
    Some(DesktopSeed {
        cache,
        path: path.to_owned(),
        _lock: lock,
    })
}
fn bounded_cache_bytes(value: &Cache, limit: u64) -> Option<Vec<u8>> {
    cache_codec::encode(value, limit, false)
}
#[cfg(test)]
fn cache_bytes(value: &mut Cache, limit: u64) -> Option<Vec<u8>> {
    cache_bytes_with_projection(value, limit, false)
}
fn cache_bytes_with_projection(
    value: &mut Cache,
    limit: u64,
    finalized_projection: bool,
) -> Option<Vec<u8>> {
    let limit = limit.min(MAX_CACHE_FILE_BYTES);
    if !value.snapshot.application_inventory_complete {
        restore_cached_applications(&mut value.snapshot, &value.index);
    }
    if !finalized_projection {
        value.snapshot.treemap_entries =
            treemap_projection(&value.snapshot, &value.index, &value.snapshot.entries);
    }
    if let Some(data) = cache_codec::encode(value, limit, true) {
        return Some(data);
    }
    // The persisted display projection must never displace usable rows.
    // A sealed compact v4 header preserves every row at a tight budget.
    let projection = std::mem::take(&mut value.snapshot.treemap_entries);
    if let Some(data) = bounded_cache_bytes(value, limit) {
        return Some(data);
    }
    // File detail is optional. Under shared publication pressure preserve the
    // directory index first; omitted files remain in reliable residual totals.
    value.file_details = FileDetails::default();
    value.snapshot.treemap_entries = projection;
    if let Some(data) = cache_codec::encode(value, limit, true) {
        return Some(data);
    }
    value.snapshot.treemap_entries.clear();
    if let Some(data) = bounded_cache_bytes(value, limit) {
        return Some(data);
    }
    // Keep a useful prefix of directory depth levels rather than discarding the
    // entire index if very long names or unusual paths exhaust the cache file.
    let index = std::mem::take(&mut value.index);
    value.index_complete = false;
    value.snapshot.view_detail_complete = false;
    let mut used = bounded_cache_bytes(value, limit)?.len() as u64;
    let roots: Vec<_> = value.snapshot.roots.iter().map(Path::new).collect();
    let prefix = cache_codec::root_prefix(&value.snapshot.roots);
    let mut rows: Vec<_> = index
        .into_iter()
        .map(|(path, row)| {
            let depth = roots
                .iter()
                .filter_map(|root| Path::new(&path).strip_prefix(root).ok())
                .map(|relative| relative.components().count())
                .min()
                .unwrap_or(usize::MAX);
            (depth, std::cmp::Reverse(row.allocated_bytes), path, row)
        })
        .collect();
    rows.sort_unstable_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    for (_, _, path, row) in rows {
        let additional = cache_codec::index_row_len(&path, &row, prefix) as u64;
        if additional <= limit.saturating_sub(used) {
            used += additional;
            value.index.insert(path, row);
        }
    }
    value.snapshot.treemap_entries =
        treemap_projection(&value.snapshot, &value.index, &value.snapshot.entries);
    if let Some(data) = cache_codec::encode(value, limit, true) {
        return Some(data);
    }
    // At the hard byte limit, prioritize retained directory rows. Older v4
    // readers and the reopen compatibility path can rebuild the projection.
    value.snapshot.treemap_entries.clear();
    bounded_cache_bytes(value, limit)
}
struct CacheFile {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
    identity: Option<(u64, u64)>,
}
fn cache_files(directory: &Path, clean_stale_temporary: bool) -> std::io::Result<Vec<CacheFile>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let is_snapshot = path.extension().is_some_and(|e| e == "json")
            || path
                .file_name()
                .is_some_and(|name| name == "history.catalog");
        let is_index = path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.ends_with(".tree.cubt")
                || name.ends_with(".dense.cubd")
                || name.ends_with(".index.sqlite")
                || name.contains(".index.sqlite-")
        });
        let is_temporary = path.extension().is_some_and(|e| e == "tmp");
        if !(is_snapshot || is_index || is_temporary) {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        if is_temporary
            && clean_stale_temporary
            && modified
                .elapsed()
                .is_ok_and(|age| age >= Duration::from_secs(60))
        {
            let _ = fs::remove_file(path);
            continue;
        }
        files.push(CacheFile {
            path,
            bytes: allocated(&metadata),
            modified,
            #[cfg(unix)]
            identity: Some((metadata.dev(), metadata.ino())),
            #[cfg(not(unix))]
            identity: None,
        });
    }
    Ok(files)
}
fn cache_allocated_bytes(files: &[CacheFile]) -> u64 {
    let mut seen = HashSet::new();
    files
        .iter()
        .filter(|file| file.identity.is_none_or(|identity| seen.insert(identity)))
        .map(|file| file.bytes)
        .sum()
}
// Full snapshots, retained history, checkpoints and the small catalog share one
// physical allocation budget. Shared immutable hard links count once, including
// during rotation; deleting one link never claims its still-linked bytes freed.
fn trim_cache_directory(
    directory: &Path,
    keep: Option<&Path>,
    byte_limit: u64,
    file_limit: usize,
) -> std::io::Result<u64> {
    trim_cache_directory_with_policy(directory, keep, byte_limit, file_limit, true, &[])
}
fn trim_cache_directory_with_policy(
    directory: &Path,
    keep: Option<&Path>,
    byte_limit: u64,
    file_limit: usize,
    evict_snapshots: bool,
    protected_baselines: &[PathBuf],
) -> std::io::Result<u64> {
    let priorities = if evict_snapshots {
        history::priorities(directory)
    } else {
        HashMap::new()
    };
    let mut files = cache_files(directory, true)?;
    let mut bytes = cache_allocated_bytes(&files);
    let snapshot_count = |files: &[CacheFile]| {
        files
            .iter()
            .filter(|file| {
                file.path
                    .file_name()
                    .is_none_or(|name| name != "history.catalog")
            })
            .count()
    };
    let mut count = snapshot_count(&files);
    // The catalog ranks only snapshots. Also retain the most recently used
    // complete snapshot/tree pair when trimming without an explicit keep path
    // (for example after a cache-limit change). Orphaned trees get no boost.
    let trees: HashSet<_> = files
        .iter()
        .filter(|file| file.path.to_string_lossy().ends_with(".tree.cubt"))
        .map(|file| file.path.with_extension("").with_extension("json"))
        .collect();
    let active = files
        .iter()
        .filter(|file| trees.contains(&file.path))
        .max_by_key(|file| file.modified)
        .map(|file| (file.path.clone(), file.path.with_extension("tree.cubt")));
    let kept_dense = keep.map(|path| {
        if path.to_string_lossy().ends_with(".partial.json")
            || path.to_string_lossy().ends_with(".tree.cubt")
        {
            path.with_extension("").with_extension("dense.cubd")
        } else {
            path.with_extension("dense.cubd")
        }
    });
    files.sort_by_key(|file| {
        let priority = priorities.get(&file.path).copied().unwrap_or(1);
        (
            if active
                .as_ref()
                .is_some_and(|(snapshot, _)| *snapshot == file.path)
            {
                priority.max(112)
            } else if active.as_ref().is_some_and(|(_, tree)| *tree == file.path) {
                111 // Above other scopes' current snapshots, below an explicit pin.
            } else if file.path.to_string_lossy().ends_with(".dense.cubd") {
                // Optional even for the active scope. Drop it before its
                // CUBT under pressure, but after stale snapshots and ledgers.
                if kept_dense.as_ref() == Some(&file.path)
                    || active.as_ref().is_some_and(|(snapshot, _)| {
                        snapshot.with_extension("dense.cubd") == file.path
                    })
                {
                    110
                } else {
                    0
                }
            } else if file.path.to_string_lossy().ends_with(".partial.json") {
                0
            } else if file.path.to_string_lossy().contains(".index.sqlite") {
                // Measured history cannot be rebuilt from the current filesystem.
                5
            } else {
                priority
            },
            file.modified,
        )
    });
    let candidates: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
    for path in candidates {
        if bytes <= byte_limit && count <= file_limit {
            break;
        }
        if keep.is_some_and(|keep| {
            path == keep
                || (keep.to_string_lossy().ends_with(".partial.json")
                    && (path == keep.with_extension("").with_extension("json")
                        || path == keep.with_extension("").with_extension("tree.cubt")))
                || (keep.extension().is_some_and(|e| e == "json")
                    && path == keep.with_extension("tree.cubt"))
                || (keep.to_string_lossy().ends_with(".tree.cubt")
                    && path.with_extension("tree.cubt") == keep
                    && path.extension().is_some_and(|e| e == "json"))
                || (keep.to_string_lossy().ends_with(".index.sqlite")
                    && path
                        .to_string_lossy()
                        .starts_with(&format!("{}-", keep.display())))
        }) || protected_baselines.contains(&path)
            || path
                .file_name()
                .is_some_and(|name| name == "history.catalog")
            || (!evict_snapshots && active.as_ref().is_some_and(|(_, tree)| path == *tree))
            || (!evict_snapshots
                && path.extension().is_some_and(|ext| ext == "json")
                && !path.to_string_lossy().ends_with(".partial.json"))
        {
            continue;
        }
        // SQLite and its recovery files are one rebuildable eviction unit.
        // Never leave a hot journal attached to a later, unrelated new database.
        let name = path.to_string_lossy();
        let group = name
            .find(".index.sqlite")
            .map(|position| &name[..position + ".index.sqlite".len()]);
        let evictions: Vec<_> = files
            .iter()
            .filter(|file| {
                group.is_some_and(|base| {
                    file.path.to_string_lossy() == base
                        || file.path.to_string_lossy().starts_with(&format!("{base}-"))
                }) || file.path == path
            })
            .map(|file| file.path.clone())
            .collect();
        for eviction in evictions {
            match fs::remove_file(&eviction) {
                Ok(()) => files.retain(|file| file.path != eviction),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    files.retain(|file| file.path != eviction)
                }
                Err(_) => {}
            }
        }
        bytes = cache_allocated_bytes(&files);
        count = snapshot_count(&files);
    }
    if bytes > byte_limit || count > file_limit {
        return Err(std::io::Error::other(
            "Some cached snapshots could not be evicted",
        ));
    }
    Ok(bytes)
}
// Caller holds CACHE_STORAGE. The envelope includes the existing database and
// its journal; reserve the rest before SQLite is allowed to allocate any pages.
fn reserve_incremental_bytes(db_path: &Path, envelope_bytes: u64) -> Result<(), String> {
    let directory = db_path.parent().ok_or("Missing index directory")?;
    fs::create_dir_all(directory).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    let files = cache_files(directory, false).map_err(|e| e.to_string())?;
    let prefix = format!("{}-", db_path.display());
    let own: Vec<_> = files
        .into_iter()
        .filter(|file| file.path == db_path || file.path.to_string_lossy().starts_with(&prefix))
        .collect();
    let additional = envelope_bytes.saturating_sub(cache_allocated_bytes(&own));
    let limit = configured_cache_limit() * MIB - CATALOG_RESERVE_BYTES;
    let target = limit
        .checked_sub(additional)
        .ok_or("Incremental store exceeds cache budget")?;
    // Decline optional SQLite storage instead of evicting an endpoint or baseline.
    trim_cache_directory_with_policy(directory, Some(db_path), target, usize::MAX, false, &[])
        .map_err(|e| e.to_string())?;
    Ok(())
}
fn trim_configured_cache(directory: &Path, keep: Option<&Path>) -> std::io::Result<u64> {
    let _storage = cache_storage_lock().lock().map_err(std::io::Error::other)?;
    trim_cache_directory(
        directory,
        keep,
        configured_cache_limit() * MIB - CATALOG_RESERVE_BYTES,
        usize::MAX,
    )
}
fn touch_cache(path: &Path) {
    let Ok(_storage) = cache_storage_lock().lock() else {
        return;
    };
    if let Some(file) = open_cache_file(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}
// The generation is checked at rename, after serialization and the temporary write.
// A stale writer can never replace the last good snapshot or checkpoint.
fn write_cache(key: &str, run: &Run, partial: bool) -> bool {
    let Ok(mut snapshot) = run.snapshot.lock().map(|s| s.clone()) else {
        return false;
    };
    if !partial && (!reusable_snapshot(&snapshot) || run.cancelled.load(Ordering::Relaxed)) {
        return false;
    }
    let scan_id = snapshot.scan_id.clone();
    snapshot.history_save_failed = false;
    if partial {
        snapshot.status = "cancelled".into();
        snapshot.coverage_complete = false;
    }
    let mut value = Cache {
        version: CACHE_VERSION,
        key: key.into(),
        snapshot,
        index: DirectoryIndex::new(),
        index_complete: !partial && run.index_complete.load(Ordering::Relaxed),
        file_details: FileDetails::default(),
    };
    let Some(path) = (if partial {
        checkpoint_file(key)
    } else {
        cache_file(key)
    }) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Repeated chmod can generate an event on the cache's parent,
        // outside the internal path filter, during every auto-publication.
        if !fs::metadata(parent).is_ok_and(|m| m.permissions().mode() & 0o7777 == 0o700) {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    static NEXT_WRITE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let write_id = NEXT_WRITE.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_extension(format!("{scan_id}-{write_id}.tmp"));
    // Admission precedes the temporary write, including conservative allocation
    // headroom and the independent small history-catalog publication reserve.
    let Ok(mut reg) = registry().lock() else {
        return false;
    };
    if ![reg.active.as_deref(), reg.focused.as_deref()].contains(&Some(scan_id.as_str())) {
        return false;
    }
    let Ok(_storage) = cache_storage_lock().lock() else {
        return false;
    };
    let protected_baselines = if partial {
        Vec::new()
    } else {
        history::publication_baselines(
            key,
            value.snapshot.index_policy_version,
            value.snapshot.updated_at_ms,
        )
    };
    let Ok(files) = cache_files(parent, false) else {
        return false;
    };
    let protected_files: Vec<_> = files
        .into_iter()
        .filter(|file| {
            file.path == path
                || file.path == path.with_extension("tree.cubt")
                || protected_baselines.contains(&file.path)
        })
        .collect();
    let budget = configured_cache_limit() * MIB - CATALOG_RESERVE_BYTES;
    // Compact the successor if necessary. Keep the old endpoint and either
    // comparison baseline readable even if a later write or rename fails.
    let publication_allowance =
        budget.saturating_sub(cache_allocated_bytes(&protected_files) + 128 * 1024) / 2;
    let mut unchanged = run
        .compact
        .unchanged_from
        .lock()
        .unwrap()
        .clone()
        .filter(|_| !partial);
    let limit = publication_allowance.min(MAX_CACHE_FILE_BYTES);
    let reheader = unchanged
        .as_ref()
        .and_then(|previous| cache_codec::reheader(&path, previous, &value, limit));
    let data = if reheader.is_some() {
        reheader
    } else {
        if unchanged.take().is_some() {
            // The predecessor may have been evicted or outgrown the current
            // budget. Only a fully resident payload can replace it safely.
            if !run.compact.shared_index.load(Ordering::Acquire)
                || run.compact.details_pending.load(Ordering::Acquire)
            {
                return false;
            }
            run.compact.unchanged_from.lock().unwrap().take();
        }
        // Serialize directly from resident rows. Only a constrained budget
        // requiring destructive compaction needs a private copy of the tables.
        let encoded = if !partial
            && run.managed
            && reg.runs.contains_key(&scan_id)
            && value.snapshot.application_inventory_complete
        {
            let index = run.index.lock().unwrap();
            let details = run.file_details.lock().unwrap();
            cache_codec::encode_tables(&value, &index, &details, limit, true)
        } else {
            None
        };
        encoded
            .or_else(|| {
                if !partial {
                    value.index = run.index.lock().ok()?.clone();
                    value.file_details = run.file_details.lock().ok()?.clone();
                }
                cache_bytes_with_projection(&mut value, limit, !partial && run.managed)
            })
            .map(|mut bytes| {
                if !partial && run.managed && cfg!(target_os = "macos") {
                    cache_codec::reserve_header(&mut bytes, limit);
                }
                (bytes, None)
            })
    };
    let Some((data, source)) = data else {
        return false;
    };
    let reservation = (data.len() as u64)
        .saturating_mul(2)
        .saturating_add(128 * 1024);
    let Some(available) = budget.checked_sub(reservation) else {
        return false;
    };
    if trim_cache_directory_with_policy(
        parent,
        Some(&path),
        available,
        usize::MAX,
        !partial,
        &protected_baselines,
    )
    .is_err()
    {
        return false;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(target_os = "macos")]
    let cloned = source
        .as_ref()
        .and_then(|f| cache_codec::clone_for_header(f, &temp));
    #[cfg(not(target_os = "macos"))]
    let cloned = source.and(None::<fs::File>);
    let (mut file, payload) = match cloned {
        Some(file) => {
            let end = 12 + u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
            (file, &data[..end])
        }
        None => {
            let Ok(file) = options.open(&temp) else {
                return false;
            };
            (file, data.as_slice())
        }
    };
    use std::io::Write;
    let newer_checkpoint_exists = partial
        && read_locked_cache(&path, key, true, true).is_some_and(|existing| {
            existing.snapshot.scan_id == scan_id
                && (
                    existing.snapshot.updated_at_ms,
                    existing.snapshot.scanned_files,
                    existing.snapshot.scanned_directories,
                ) > (
                    value.snapshot.updated_at_ms,
                    value.snapshot.scanned_files,
                    value.snapshot.scanned_directories,
                )
        });
    // Keep the last complete generation before publishing the replacement. The
    // registry lock keeps the writer current, and readers only see whole files.
    let published = !newer_checkpoint_exists
        && file.write_all(payload).is_ok()
        && file.sync_all().is_ok()
        && (partial
            || if run.compact.background.is_some() {
                !protected_baselines.contains(&path)
                    || history::archive_snapshot(&path, write_id, true)
            } else {
                archive_previous_cache(key, &path, &scan_id, write_id)
            })
        && fs::rename(&temp, &path).is_ok();
    if !published {
        let _ = fs::remove_file(temp);
        return false;
    }
    if !partial {
        // A reheader replaces the inode. Bind lazy navigation to the new
        // file while publication still holds the namespace storage lock.
        if unchanged.is_some() {
            if let Some((_, Some(locator))) = cache_codec::read_reopen(&path) {
                let lazy = LazyResidentIndex::new(locator);
                if run.compact.shared_index.load(Ordering::Acquire) {
                    *lazy.state.lock().unwrap() = LazyIndexState::Loaded;
                }
                let _ = run.lazy_index.set(lazy);
            }
        }
        if !run.compact.defer_tree(&value.snapshot.scan_method) {
            let started = Instant::now();
            run.compact.persist(&path, budget);
            run.compact.trace.add("cubt_persist_ms", started.elapsed());
        }
        // Avoid keeping a second full index copy for every past scan.
        reg.cached.clear();
        if !reg.runs.contains_key(&scan_id) {
            reg.cached.insert(key.into(), value);
        }
        if let Some(checkpoint) = checkpoint_file(key) {
            let _ = fs::remove_file(checkpoint);
        }
    }
    true
}
fn archive_previous_cache(key: &str, path: &Path, scan_id: &str, write_id: u64) -> bool {
    let Some(existing) = read_reopened_cache_at(path, key, false).map(|c| c.value) else {
        return true;
    };
    if existing.snapshot.scan_id == scan_id {
        return true;
    }
    let Some(previous) = previous_cache_file(key) else {
        return false;
    };
    if !history::archive_snapshot(&previous, write_id, false) {
        return false;
    }
    let temporary = previous.with_extension(format!("{scan_id}-{write_id}.tmp"));
    // Hard links retain the already-synced immutable file without serializing or
    // copying a second full index. Rename keeps baseline readers on a whole file.
    let archived = fs::hard_link(path, &temporary)
        .and_then(|()| fs::rename(&temporary, &previous))
        .is_ok();
    let _ = fs::remove_file(temporary);
    archived
}

#[cfg(test)]
fn run_from_cache(cached: Cache, allow_protected: bool) -> Arc<Run> {
    run_from_reopened_cache(cached.into(), allow_protected)
}

fn run_from_reopened_cache(reopened: ReopenedCache, allow_protected: bool) -> Arc<Run> {
    let ReopenedCache {
        value: mut cached,
        locator,
    } = reopened;
    cached.snapshot.cache_hit = true;
    cached.snapshot.scan_method = "cached".into();
    cached.snapshot.freshness = "cached".into();
    cached.snapshot.cache_age_ms = now_ms().saturating_sub(cached.snapshot.updated_at_ms);
    if locator.is_none() && !cached.snapshot.application_inventory_complete {
        restore_cached_applications(&mut cached.snapshot, &cached.index);
    }
    if cached.snapshot.status != "complete" {
        cached.snapshot.treemap_entries.clear();
    } else if locator.is_none() {
        cached.snapshot.treemap_entries =
            treemap_projection(&cached.snapshot, &cached.index, &cached.snapshot.entries);
    }
    Arc::new(Run {
        allow_protected,
        snapshot: Mutex::new(cached.snapshot),
        cancelled: AtomicBool::new(false),
        measurement_gap: AtomicBool::new(false),
        index_budget: Mutex::new(IndexBudget::default()),
        index_limited: AtomicBool::new(!cached.index_complete),
        shallow_limited: AtomicBool::new(false),
        finalization: Mutex::new(()),
        finalized: AtomicBool::new(true),
        managed: false,
        compact: {
            let state = compact_tree::State::default();
            state
                .details_pending
                .store(cached.file_details.rows.is_empty(), Ordering::Relaxed);
            *state.last_flush.lock().unwrap() = Some(Instant::now());
            state
        },
        recorder: Mutex::new(None),
        file_details: Mutex::new(cached.file_details),
        file_details_full: AtomicBool::new(true),
        file_detail_limit_mib: configured_cache_limit(),
        index: Mutex::new(cached.index.into()),
        lazy_index: locator
            .map(LazyResidentIndex::new)
            .map(OnceLock::from)
            .unwrap_or_default(),
        index_complete: AtomicBool::new(cached.index_complete),
    })
}

fn restore_cached_applications(snapshot: &mut DiskScan, index: &DirectoryIndex) {
    let user_applications = home().ok().map(|home| home.join("Applications"));
    let is_installed =
        |path: &str| installed_application(Path::new(path), user_applications.as_deref());
    let mut remaining = MAX_APPLICATIONS.saturating_sub(
        snapshot
            .applications
            .iter()
            .filter(|app| is_installed(&app.path))
            .count(),
    );
    let mut seen: HashSet<_> = snapshot
        .applications
        .iter()
        .map(|app| app.path.clone())
        .collect();
    // Legacy snapshots used a single application cap. Recover any measured
    // installed rows that were displaced, without reading the live filesystem.
    for row in snapshot.entries.iter().chain(index.values()) {
        if remaining == 0 {
            break;
        }
        if row.kind == "application"
            && is_installed(&row.path)
            && primary_application(Path::new(&row.path))
            && seen.insert(row.path.clone())
        {
            snapshot.applications.push(DiskApplication::from(row));
            remaining -= 1;
        }
    }
}
fn clear_active(scan_id: &str) {
    if let Ok(mut reg) = registry().lock() {
        if reg.active.as_deref() == Some(scan_id) {
            reg.active = None;
            compact_tree::resume_reopen(&mut reg);
        }
        if reg.focused.as_deref() == Some(scan_id) {
            reg.focused = None;
        }
    }
}
fn finish_run(key: &str, run: &Arc<Run>) {
    let Ok(_publication) = run.finalization.lock() else {
        return;
    };
    if run.finalized.load(Ordering::Relaxed) {
        return;
    }
    let (scan_id, complete) = run
        .snapshot
        .lock()
        .map(|s| {
            (
                s.scan_id.clone(),
                reusable_snapshot(&s) && !run.cancelled.load(Ordering::Relaxed),
            )
        })
        .unwrap_or_default();
    if run.compact.background.is_some() && !complete {
        // A failed silent patch must not displace a user checkpoint or
        // become the newest cached measurement. Remove it before finalizing.
        if let Ok(mut reg) = registry().lock() {
            reg.runs.remove(&scan_id);
        }
        run.finalized.store(true, Ordering::Release);
        clear_active(&scan_id);
        return;
    }
    let background = run.compact.background.is_some();
    let flush = !background || run.compact.background_flush_due();
    let started = Instant::now();
    let saved = flush && write_cache(key, run, !complete);
    let elapsed = started.elapsed();
    let snapshot = run.snapshot.lock().unwrap().clone();
    let incremental = snapshot.scan_method == "incremental";
    let deferred = saved && complete && run.compact.defer_tree(&snapshot.scan_method);
    if flush {
        *run.compact.last_flush.lock().unwrap() = Some(Instant::now());
        run.compact.trace.add("write_cache_ms", elapsed);
    }
    if complete && !saved && !background {
        run.snapshot.lock().unwrap().history_save_failed = true;
    }
    let published = complete && (saved || background);
    if published {
        let mut reg = registry().lock().unwrap();
        // cached is the fallback for nonresident runs. Invalidate any stale
        // entry atomically with exposing the new generation in runs.
        if background {
            reg.cached.remove(key);
        }
        compact_tree::retire_predecessors(&reg, run, &snapshot);
        run.compact.memory_only.store(!saved, Ordering::Release);
        run.finalized.store(true, Ordering::Release);
        compact_tree::published(&mut reg, run, &snapshot);
    } else {
        run.finalized.store(true, Ordering::Release);
    }
    run.compact.trace.ready();
    if deferred {
        compact_tree::queue_tree(run, key, &scan_id);
        #[cfg(test)]
        compact_tree::join_persistence();
    } else if incremental {
        run.compact.trace.finish();
    }
    clear_active(&scan_id);
}
pub(crate) fn disk_persistence_busy() -> bool {
    // A terminal scan stays active through queue_tree. Check the coordinator
    // first so quiescence cannot slip between CUBC publication and enqueue.
    let publishing = registry()
        .try_lock()
        .map_or(true, |reg| reg.active.is_some() || reg.focused.is_some());
    publishing || compact_tree::persistence_busy()
}
fn shutdown_publication_key(run: &Run) -> Option<String> {
    // Serialize with the transition to complete. A running audit must not
    // enqueue a new companion after the EOF drain.
    let snapshot = run.snapshot.lock().unwrap();
    if snapshot.status == "running" {
        run.cancelled.store(true, Ordering::Release);
    }
    (snapshot.status == "complete").then(|| {
        cache_key(
            &snapshot.roots.iter().map(PathBuf::from).collect::<Vec<_>>(),
            run.allow_protected,
        )
    })
}

pub(crate) fn join_disk_persistence() {
    // Stop new admissions before joining terminal coordinators. One may
    // still be between the CUBC rename and enqueueing its companion.
    let pending = registry().lock().unwrap().begin_shutdown();
    for run in pending {
        if let Some(key) = shutdown_publication_key(&run) {
            finish_run(&key, &run);
        }
    }
    compact_tree::join_persistence();
}
pub(crate) fn enable_background_watcher() {
    compact_tree::enable_background_watcher();
}
pub(crate) fn get_disk_watch_status() -> impl Serialize {
    compact_tree::watch_status()
}

pub fn start_disk_scan(path: Option<String>, refresh: bool) -> Result<DiskScan, String> {
    start_disk_scan_with_options(path, refresh, false)
}
pub fn start_disk_scan_with_options(
    path: Option<String>,
    refresh: bool,
    allow_protected: bool,
) -> Result<DiskScan, String> {
    start_disk_scan_impl(path, refresh, allow_protected, None)
}
pub fn start_disk_scan_with_mode(
    path: Option<String>,
    refresh: bool,
    allow_protected: bool,
    mode: Option<String>,
) -> Result<DiskScan, String> {
    match mode.as_deref().unwrap_or("auto") {
        "auto" => start_disk_scan_impl(path, refresh, allow_protected, None),
        "full" => start_disk_scan_mode_impl(path, true, allow_protected, None, true, None),
        _ => Err("Disk scan mode must be auto or full".into()),
    }
}
fn start_disk_scan_impl(
    path: Option<String>,
    refresh: bool,
    allow_protected: bool,
    inspect_source_id: Option<&str>,
) -> Result<DiskScan, String> {
    start_disk_scan_mode_impl(
        path,
        refresh,
        allow_protected,
        inspect_source_id,
        false,
        None,
    )
}
fn start_disk_scan_mode_impl(
    path: Option<String>,
    refresh: bool,
    allow_protected: bool,
    inspect_source_id: Option<&str>,
    force_full: bool,
    background: Option<&str>,
) -> Result<DiskScan, String> {
    loop {
        let roots = lexical_roots(path.clone(), allow_protected)?;
        let key = cache_key(&roots, allow_protected);
        let mut registry = registry()
            .lock()
            .map_err(|_| "Disk scan registry unavailable")?;
        if registry.shutting_down {
            return Err("Disk scan service is shutting down".into());
        }
        if let Some(generation) = background {
            if registry.active.is_some()
                || registry.focused.is_some()
                || registry.pending_reopen.is_some()
                || !compact_tree::still_watching(generation)
            {
                return Err("Background scan superseded".into());
            }
        }
        // Observe the active status once. A worker may finish immediately after
        // this snapshot, but a running response remains safe to poll. Reading its
        // status twice could otherwise fall through to an older last-good cache.
        let mut finished = None;
        for id in [registry.active.as_ref(), registry.focused.as_ref()]
            .into_iter()
            .flatten()
        {
            let Some(run) = registry.runs.get(id).cloned() else {
                continue;
            };

            let snapshot = run
                .snapshot
                .lock()
                .map_err(|_| "Disk scan unavailable")?
                .clone();
            if snapshot.status != "running" {
                let source_key = cache_key(
                    &snapshot.roots.iter().map(PathBuf::from).collect::<Vec<_>>(),
                    run.allow_protected,
                );
                finished = Some((source_key, run));
                break;
            }
            // A checkpoint shares its source ID. Preserve the actual worker.
            if run.compact.background.is_none()
                && (!refresh || inspect_source_id.is_some())
                && run.allow_protected == allow_protected
                && snapshot.roots == roots.iter().map(|p| string(p)).collect::<Vec<_>>()
                && !run.cancelled.load(Ordering::Relaxed)
            {
                return Ok(snapshot);
            }
        }
        if let Some((source_key, run)) = finished {
            drop(registry);
            finish_run(&source_key, &run);
            continue;
        }
        let inspect_refresh = refresh && inspect_source_id.is_some();
        let reusable_after_refresh = |snapshot: &DiskScan| {
            reusable_snapshot(snapshot) && snapshot.index_policy_version >= INDEX_POLICY_VERSION
        };
        if inspect_refresh {
            // A second request can have observed an old cache just before a
            // concurrent inspection finished upgrading it. Recheck the new
            // exact result under the same lock used to start a worker.
            let exact_roots: Vec<_> = roots.iter().map(|p| string(p)).collect();
            let ready = registry
                .runs
                .values()
                .filter(|run| run.allow_protected == allow_protected && run.visible_to_foreground())
                .filter_map(|run| run.snapshot.lock().ok())
                .filter(|snapshot| {
                    snapshot.roots == exact_roots && reusable_after_refresh(snapshot)
                })
                .max_by_key(|snapshot| (snapshot.updated_at_ms, snapshot.started_at_ms));
            if let Some(snapshot) = ready {
                let mut snapshot = snapshot.clone();
                snapshot.cache_hit = true;
                snapshot.cache_age_ms = now_ms().saturating_sub(snapshot.updated_at_ms);
                return Ok(snapshot);
            }
        }
        if !refresh || inspect_refresh {
            if let Some(mut snapshot) = registry.live_snapshot(&roots, allow_protected, false) {
                if inspect_source_id.is_none() && background.is_none() {
                    compact_tree::reopen(&mut registry, &snapshot.scan_id);
                }
                snapshot.cache_hit = true;
                snapshot.cache_age_ms = now_ms().saturating_sub(snapshot.updated_at_ms);
                return Ok(snapshot);
            }
            let eligible = |cache: &Cache| !refresh || reusable_after_refresh(&cache.snapshot);
            if let Some(cached) = registry
                .cached
                .get(&key)
                .filter(|cache| eligible(cache))
                .cloned()
                .map(|cache| {
                    if let Some(path) = cache_file(&key) {
                        touch_cache(&path);
                        if let Some(directory) = path.parent() {
                            let _ = trim_configured_cache(directory, Some(&path));
                        }
                    }
                    ReopenedCache::from(cache)
                })
                .or_else(|| read_reopened_cache(&key).filter(|cache| eligible(&cache.value)))
            {
                let run = run_from_reopened_cache(cached, allow_protected);
                let snapshot = run
                    .snapshot
                    .lock()
                    .map_err(|_| "Disk scan unavailable")?
                    .clone();
                if !registry.runs.contains_key(&snapshot.scan_id) {
                    registry.reserve_run_slot(inspect_source_id, None)?;
                }
                registry.runs.entry(snapshot.scan_id.clone()).or_insert(run);
                if inspect_source_id.is_none() {
                    compact_tree::reopen(&mut registry, &snapshot.scan_id);
                }
                return Ok(snapshot);
            }
        }
        let source = inspect_source_id
            .and_then(|id| registry.runs.get(id))
            .cloned();
        let focused = registry.active.is_some()
            && registry.focused.is_none()
            && source.as_ref().is_some_and(|source| {
                let contains_target = |run: &Run| {
                    run.allow_protected == allow_protected
                        && run.snapshot.lock().is_ok_and(|snapshot| {
                            roots.len() == 1
                                && snapshot.roots.iter().any(|root| roots[0].starts_with(root))
                        })
                };
                contains_target(source)
                    && registry
                        .active
                        .as_ref()
                        .and_then(|id| registry.runs.get(id))
                        .is_some_and(|active| contains_target(active))
            });
        if background.is_none()
            && registry
                .active
                .as_ref()
                .and_then(|id| registry.runs.get(id))
                .is_some_and(|r| r.compact.background.is_some())
        {
            // A manual scan arriving during auto-sync gets priority as soon
            // as the pending publication is complete, never a busy error.
            drop(registry);
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if (registry.active.is_some() || registry.focused.is_some()) && !focused {
            drop(registry);
            if let (Some(source), Some(target)) = (&source, roots.first()) {
                validate_inspection_target(source, target)?;
            }
            return Err("A disk scan is already running; cancel it and wait for cancellation before starting another".into());
        }
        let roots =
            validated_roots_with_options(path.clone(), allow_protected).inspect_err(|reason| {
                if let Some(id) = background {
                    compact_tree::fail_full(id, reason.clone());
                }
            })?;
        if let (Some(source), Some(target)) = (&source, roots.first()) {
            validate_inspection_target(source, target)?;
        }
        let key = cache_key(&roots, allow_protected);
        let now = now_ms();
        static NEXT_SCAN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT_SCAN.fetch_add(1, Ordering::Relaxed);
        let snapshot = DiskScan {
            scan_id: format!("disk-{}-{now}-{unique}", std::process::id()),
            status: "running".into(),
            roots: roots.iter().map(|p| string(p)).collect(),
            started_at_ms: now,
            updated_at_ms: now,
            elapsed_ms: 0,
            scanned_files: 0,
            scanned_directories: 0,
            allocated_bytes: 0,
            logical_bytes: 0,
            current_path: String::new(),
            entries: vec![],
            treemap_entries: vec![],
            applications: vec![],
            application_copies_truncated: false,
            application_inventory_complete: false,
            issues: vec![],
            issue_count: 0,
            cache_hit: false,
            cache_age_ms: 0,
            coverage_complete: false,
            scope_note: scope_note(),
            source_roots: None,
            view_path: None,
            view_detail_complete: false,
            index_policy_version: INDEX_POLICY_VERSION,
            source_scan_id: None,
            scan_method: "full".into(),
            freshness: "updating".into(),
            history_save_failed: false,
            fallback_reason: None,
        };
        let run = Arc::new(Run {
            allow_protected,
            snapshot: Mutex::new(snapshot.clone()),
            cancelled: AtomicBool::new(false),
            measurement_gap: AtomicBool::new(false),
            index: Mutex::new(DirectoryIndex::new().into()),
            lazy_index: OnceLock::new(),
            file_details: Mutex::new(FileDetails::default()),
            file_details_full: AtomicBool::new(false),
            file_detail_limit_mib: configured_cache_limit(),
            index_complete: AtomicBool::new(false),
            index_budget: Mutex::new(IndexBudget::default()),
            index_limited: AtomicBool::new(false),
            shallow_limited: AtomicBool::new(false),
            finalization: Mutex::new(()),
            finalized: AtomicBool::new(false),
            managed: true,
            compact: compact_tree::State::new(background, inspect_source_id.is_some()),
            recorder: Mutex::new(None),
        });
        registry.reserve_run_slot(inspect_source_id, Some((&snapshot.roots, allow_protected)))?;
        if focused {
            registry.focused = Some(snapshot.scan_id.clone());
        } else {
            registry.active = Some(snapshot.scan_id.clone());
        }
        registry.runs.insert(snapshot.scan_id.clone(), run.clone());
        drop(registry);
        let failed_run = run.clone();
        let failed_key = key.clone();
        std::thread::Builder::new()
            .name("mac-disk-coordinator".into())
            .spawn(move || {
                let _audit_lease = match cache_audit_lease() {
                    Ok(lease) => lease,
                    Err(error) => {
                        if let Ok(mut snapshot) = run.snapshot.lock() {
                            snapshot.status = "failed".into();
                            snapshot.freshness = "partial".into();
                            snapshot.coverage_complete = false;
                            snapshot.fallback_reason = Some(error);
                        }
                        if run.compact.background.is_some() {
                            finish_run(&key, &run);
                            return;
                        }
                        run.finalized.store(true, Ordering::Release);
                        let scan_id = run.snapshot.lock().ok().map(|s| s.scan_id.clone());
                        if let Some(scan_id) = scan_id {
                            clear_active(&scan_id);
                        }
                        return;
                    }
                };
                let checkpoint_done = Arc::new(AtomicBool::new(false));
                std::thread::scope(|scope| {
                    let done = checkpoint_done.clone();
                    let checkpoint_run = run.clone();
                    let checkpoint_key = key.clone();
                    let checkpoint = scope.spawn(move || {
                        let mut last = Instant::now();
                        while !done.load(Ordering::Relaxed) {
                            std::thread::park_timeout(Duration::from_millis(250));
                            if checkpoint_run.compact.background.is_none()
                                && last.elapsed() >= CHECKPOINT_INTERVAL
                                && !done.load(Ordering::Relaxed)
                            {
                                write_cache(&checkpoint_key, &checkpoint_run, true);
                                last = Instant::now();
                            }
                        }
                    });
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        scan_with_incremental(
                            run.clone(),
                            roots,
                            if focused { 2 } else { scan_workers() },
                            &key,
                            force_full,
                        )
                    }));
                    if result.is_err() {
                        if let Ok(mut s) = run.snapshot.lock() {
                            s.status = "failed".into();
                            s.freshness = "partial".into();
                            s.coverage_complete = false;
                            issue(
                                &mut s,
                                Path::new(""),
                                "scan-failed",
                                "Disk scan worker failed".into(),
                            );
                        }
                    }
                    checkpoint_done.store(true, Ordering::Relaxed);
                    checkpoint.thread().unpark();
                });
                finish_run(&key, &run);
            })
            .map_err(|e| {
                if let Ok(mut snapshot) = failed_run.snapshot.lock() {
                    snapshot.status = "failed".into();
                    snapshot.freshness = "partial".into();
                    snapshot.coverage_complete = false;
                }
                if background.is_some() {
                    finish_run(&failed_key, &failed_run);
                } else {
                    clear_active(&snapshot.scan_id);
                }
                format!("Cannot start disk scan: {e}")
            })?;
        return Ok(snapshot);
    }
}
pub fn get_disk_scan(scan_id: String) -> Result<DiskScan, String> {
    let run = registry()
        .lock()
        .map_err(|_| "Disk scan registry unavailable")?
        .runs
        .get(&scan_id)
        .cloned()
        .ok_or("Unknown disk scan ID")?;
    let mut snapshot = run
        .snapshot
        .lock()
        .map_err(|_| "Disk scan unavailable")?
        .clone();
    if snapshot.status == "running" {
        snapshot.elapsed_ms = now_ms().saturating_sub(snapshot.started_at_ms);
    } else {
        if run.managed || !run.finalized.load(Ordering::Acquire) {
            // Returning a terminal status tells Electron it can release the active scan.
            // Join publication, then read back the outcome of the attempted save.
            let key = cache_key(
                &snapshot.roots.iter().map(PathBuf::from).collect::<Vec<_>>(),
                run.allow_protected,
            );
            finish_run(&key, &run);
        }
        snapshot.history_save_failed = run
            .snapshot
            .lock()
            .map_err(|_| "Disk scan unavailable")?
            .history_save_failed;
    }
    if snapshot.cache_hit {
        snapshot.cache_age_ms = now_ms().saturating_sub(snapshot.updated_at_ms);
    }
    Ok(snapshot)
}
/// Compare archived measurements only. This endpoint never lists or stats the
/// selected filesystem path, so a permission change cannot turn unknown into zero.
pub fn get_disk_scan_comparison(
    scan_id: String,
    path: Option<String>,
) -> Result<DiskScanComparison, String> {
    get_disk_scan_comparison_with_baseline(scan_id, path, None)
}

pub fn list_disk_scan_history(scan_id: String) -> Result<history::Listing, String> {
    let snapshot = get_disk_scan(scan_id.clone())?;
    let run = registry()
        .lock()
        .map_err(|_| "Disk scan registry unavailable")?
        .runs
        .get(&scan_id)
        .cloned()
        .ok_or("Unknown disk scan ID")?;
    let key = cache_key(
        &snapshot.roots.iter().map(PathBuf::from).collect::<Vec<_>>(),
        run.allow_protected,
    );
    let rows = history::records(&key, snapshot.index_policy_version);
    Ok(history::Listing {
        scope_id: history::scope_id(&key, snapshot.index_policy_version),
        current: rows
            .iter()
            .find(|row| row.is_current())
            .map(|row| row.summary.clone()),
        snapshots: rows
            .into_iter()
            .filter(|row| !row.is_current())
            .map(|row| row.summary)
            .collect(),
    })
}

pub fn get_disk_scan_comparison_with_baseline(
    scan_id: String,
    path: Option<String>,
    baseline_id: Option<String>,
) -> Result<DiskScanComparison, String> {
    let snapshot = get_disk_scan(scan_id.clone())?;
    let run = registry()
        .lock()
        .map_err(|_| "Disk scan registry unavailable")?
        .runs
        .get(&scan_id)
        .cloned()
        .ok_or("Unknown disk scan ID")?;
    let scope = path
        .as_deref()
        .map(|path| source_directory_path(&run, path))
        .transpose()?;
    let comparison_scope = scope.as_ref().map(|path| string(path));
    let key = cache_key(
        &snapshot.roots.iter().map(PathBuf::from).collect::<Vec<_>>(),
        run.allow_protected,
    );
    let mut result = DiskScanComparison {
        status: if snapshot.status == "running" {
            "scanning"
        } else {
            "unavailable"
        }
        .into(),
        refreshing: false,
        baseline_id: baseline_id.clone(),
        current_id: None,
        baseline_started_at_ms: None,
        baseline_updated_at_ms: None,
        current_started_at_ms: snapshot.started_at_ms,
        current_updated_at_ms: snapshot.updated_at_ms,
        roots: snapshot.roots.clone(),
        entries: vec![],
        growth_leaders: vec![],
        growth_bytes: 0,
        reduction_bytes: 0,
        net_bytes: 0,
        limited: false,
    };
    // The comparison is between archived endpoints. A failed or stopped new
    // measurement has no bearing on whether those endpoints are readable.
    let rows = history::records(&key, snapshot.index_policy_version);
    let Some(current_row) = rows.iter().find(|row| row.is_current()) else {
        if baseline_id.is_some() {
            result.status = "baseline-unavailable".into();
        }
        return Ok(result);
    };
    if snapshot.status == "running"
        && history::snapshot_id(&key, &snapshot) == current_row.summary.id
    {
        return Ok(result);
    }
    result.current_id = Some(current_row.summary.id.clone());
    result.current_started_at_ms = current_row.summary.started_at_ms;
    result.current_updated_at_ms = current_row.summary.updated_at_ms;
    let baseline_row = if let Some(id) = baseline_id.as_deref() {
        rows.iter()
            .filter(|row| !row.is_current())
            .find(|row| row.summary.id == id)
    } else {
        // Existing callers continue to compare the adjacent retained generation.
        rows.iter().find(|row| !row.is_current())
    };
    let Some(baseline_row) = baseline_row else {
        result.status = if baseline_id.is_some() {
            "baseline-unavailable"
        } else if snapshot.status == "running" {
            "scanning"
        } else {
            "no-baseline"
        }
        .into();
        return Ok(result);
    };
    result.baseline_id = Some(baseline_row.summary.id.clone());
    let Some(current_path) = current_row.path() else {
        return Ok(result);
    };
    let Some(baseline_path) = baseline_row.path() else {
        return Ok(result);
    };
    let generation = comparison_generation_at(current_path.clone(), baseline_path.clone());
    if baseline_id.is_some() {
        history::select(
            &key,
            snapshot.index_policy_version,
            &baseline_row.summary.id,
        );
        if let Some(directory) = cache_directory() {
            let _ = trim_configured_cache(&directory, Some(&current_path));
        }
    }
    let cached = registry()
        .lock()
        .map_err(|_| "Disk scan registry unavailable")?
        .comparisons
        .iter()
        .rev()
        .find(|entry| {
            entry.key == key
                && entry.scope == comparison_scope
                && entry.result.baseline_id == result.baseline_id
                && entry.result.current_id == result.current_id
        })
        .cloned();
    if let Some(cached) = cached {
        if cached.generation.is_some()
            && cached.generation == generation
            && generation.as_ref().is_some_and(|generation| {
                comparison_generation_at(
                    generation.current_path.clone(),
                    generation.baseline_path.clone(),
                )
                .as_ref()
                    == Some(generation)
            })
        {
            let mut ready = cached.result;
            ready.refreshing = snapshot.status == "running";
            return Ok(ready);
        }
    }
    let Some(baseline) = read_cache_at(&baseline_path, &key, false).filter(|cache| {
        cache.snapshot.index_policy_version == snapshot.index_policy_version
            && history::snapshot_id(&key, &cache.snapshot) == baseline_row.summary.id
    }) else {
        result.status = if baseline_id.is_some() {
            "baseline-unavailable"
        } else {
            "no-baseline"
        }
        .into();
        return Ok(result);
    };
    let Some(current) = read_cache_at(&current_path, &key, false).filter(|cache| {
        cache.snapshot.index_policy_version == snapshot.index_policy_version
            && history::snapshot_id(&key, &cache.snapshot) == current_row.summary.id
    }) else {
        return Ok(result);
    };
    // The endpoint is a full archived measurement. Intermediate positive deltas
    // are never summed; creation and later deletion cancel at the endpoints.
    compare_archives(&baseline, &current, scope.as_deref(), &mut result);
    if result.status == "ready" {
        result.refreshing = snapshot.status == "running";
    }
    retain_comparison(&scan_id, comparison_scope, &key, generation, &result);
    Ok(result)
}

// Completed pairs are immutable. Cache only their small, bounded output; never
// retain another copy of the potentially 100k-row archive index per scope.
fn retain_comparison(
    scan_id: &str,
    scope: Option<String>,
    key: &str,
    generation: Option<ComparisonGeneration>,
    result: &DiskScanComparison,
) {
    if result.status != "ready" {
        return;
    }
    let bytes = result
        .entries
        .iter()
        .chain(&result.growth_leaders)
        .map(|row| row.path.len() + row.name.len() + row.parent_path.len() + row.kind.len() + 256)
        .sum::<usize>()
        + result.roots.iter().map(String::len).sum::<usize>()
        + scan_id.len()
        + key.len()
        + scope.as_ref().map_or(0, String::len)
        + 1024;
    if bytes > MAX_COMPARISON_MEMORY_BYTES {
        return;
    }
    // A background writer may replace archives while they are decoded. Do not
    // stamp an old computed result with a newly published pair's identities.
    if generation.as_ref().is_some_and(|generation| {
        comparison_generation_at(
            generation.current_path.clone(),
            generation.baseline_path.clone(),
        )
        .as_ref()
            != Some(generation)
    }) {
        return;
    }
    if let Ok(mut reg) = registry().lock() {
        reg.comparisons.retain(|entry| {
            entry.scan_id != scan_id
                || entry.scope != scope
                || entry.result.baseline_id != result.baseline_id
                || entry.result.current_id != result.current_id
        });
        while reg.comparisons.len() >= MAX_COMPARISON_SCOPES
            || reg
                .comparisons
                .iter()
                .map(|entry| entry.bytes)
                .sum::<usize>()
                + bytes
                > MAX_COMPARISON_MEMORY_BYTES
        {
            reg.comparisons.pop_front();
        }
        reg.comparisons.push_back(CachedComparison {
            scan_id: scan_id.into(),
            scope,
            result: result.clone(),
            bytes,
            key: key.into(),
            generation,
        });
    }
}

fn comparison_directories(cache: &Cache) -> HashMap<&str, &DiskEntry> {
    let mut rows: HashMap<_, _> = cache
        .index
        .iter()
        .map(|(path, row)| (path.as_str(), row))
        .collect();
    for row in cache
        .snapshot
        .entries
        .iter()
        .filter(|row| row.kind != "file")
    {
        rows.insert(row.path.as_str(), row);
    }
    rows
}
fn comparison_direct_coverage(rows: &HashMap<&str, &DiskEntry>) -> HashSet<String> {
    let mut represented = HashMap::<&str, u64>::new();
    for row in rows.values() {
        let count = represented.entry(row.parent_path.as_str()).or_default();
        *count = count.saturating_add(row.directory_count);
    }
    rows.values()
        .filter(|row| {
            row.complete
                && row.directory_count
                    == represented
                        .get(row.path.as_str())
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(1)
        })
        .map(|row| row.path.clone())
        .collect()
}
/// Absence propagates only through immediately connected retained directories.
/// Existing incomplete rows and missing intermediate index rows stop the proof.
fn comparison_absent_directories(
    rows: &HashMap<&str, &DiskEntry>,
    other: &HashMap<&str, &DiskEntry>,
    coverage: &HashSet<String>,
) -> HashSet<String> {
    let mut candidates: Vec<_> = other.values().collect();
    candidates.sort_unstable_by_key(|row| Path::new(&row.path).components().count());
    let mut absent = HashSet::new();
    for row in candidates {
        if !rows.contains_key(row.path.as_str())
            && (coverage.contains(&row.parent_path) || absent.contains(&row.parent_path))
        {
            absent.insert(row.path.clone());
        }
    }
    absent
}
fn comparison_files(cache: &Cache) -> HashMap<String, DiskEntry> {
    let mut files: HashMap<_, _> = cache
        .snapshot
        .entries
        .iter()
        .filter(|row| row.kind == "file" && row.complete)
        .map(|row| (row.path.clone(), row.clone()))
        .collect();
    for (path, &(bytes, logical)) in &cache.file_details.rows {
        let mut row = new_entry(Path::new(path), false);
        row.allocated_bytes = bytes;
        row.logical_bytes = logical;
        row.file_count = 1;
        row.complete = true;
        files.insert(path.clone(), row);
    }
    files
}
fn comparison_file_coverage(
    directories: &HashMap<&str, &DiskEntry>,
    files: &HashMap<String, DiskEntry>,
    directory_coverage: &HashSet<String>,
) -> HashSet<String> {
    let mut represented = HashMap::<&str, u64>::new();
    for row in directories.values() {
        let count = represented.entry(&row.parent_path).or_default();
        *count = count.saturating_add(row.file_count);
    }
    for row in files.values() {
        let count = represented.entry(&row.parent_path).or_default();
        *count = count.saturating_add(1);
    }
    directories
        .values()
        .filter(|row| {
            directory_coverage.contains(&row.path)
                && row.file_count == represented.get(row.path.as_str()).copied().unwrap_or(0)
        })
        .map(|row| row.path.clone())
        .collect()
}
fn comparison_net(before: u64, after: u64) -> i64 {
    (i128::from(after) - i128::from(before)).clamp(i128::from(i64::MIN), i128::from(i64::MAX))
        as i64
}
fn compare_archives(
    baseline: &Cache,
    current: &Cache,
    scope: Option<&Path>,
    result: &mut DiskScanComparison,
) {
    result.baseline_started_at_ms = Some(baseline.snapshot.started_at_ms);
    result.baseline_updated_at_ms = Some(baseline.snapshot.updated_at_ms);
    if baseline.snapshot.index_policy_version != current.snapshot.index_policy_version
        || baseline.snapshot.index_policy_version == 0
    {
        result.status = "unavailable".into();
        result.limited = true;
        return;
    }
    let before = comparison_directories(baseline);
    let after = comparison_directories(current);
    let before_coverage = comparison_direct_coverage(&before);
    let after_coverage = comparison_direct_coverage(&after);
    let absent_before = comparison_absent_directories(&before, &after, &before_coverage);
    let absent_after = comparison_absent_directories(&after, &before, &after_coverage);
    let in_scope = |path: &str| scope.is_none_or(|scope| Path::new(path).starts_with(scope));
    // Candidates are complete measurements in both archives, or measured
    // directories whose absence is proven by a complete immediate parent layer.
    // An asymmetric retained index row alone never proves creation/deletion.
    let paths: BTreeSet<_> = before
        .keys()
        .chain(after.keys())
        .copied()
        .filter(|path| in_scope(path))
        .collect();
    let mut partitions = BTreeMap::<String, DiskScanComparisonEntry>::new();
    for path in paths {
        let pair = match (before.get(path), after.get(path)) {
            (Some(a), Some(b)) if a.complete && b.complete => {
                Some((*a, a.allocated_bytes, b.allocated_bytes))
            }
            (Some(a), None) if a.complete && absent_after.contains(path) => {
                Some((*a, a.allocated_bytes, 0))
            }
            (None, Some(b)) if b.complete && absent_before.contains(path) => {
                Some((*b, 0, b.allocated_bytes))
            }
            _ => None,
        };
        if let Some((row, before_bytes, after_bytes)) = pair {
            partitions.insert(
                path.into(),
                DiskScanComparisonEntry {
                    path: path.into(),
                    name: row.name.clone(),
                    parent_path: row.parent_path.clone(),
                    kind: "directory".into(),
                    before_bytes,
                    after_bytes,
                    growth_bytes: 0,
                    reduction_bytes: 0,
                    net_bytes: 0,
                    detail_limited: true,
                },
            );
        }
    }
    let old_files = comparison_files(baseline);
    let new_files = comparison_files(current);
    let old_file_coverage = comparison_file_coverage(&before, &old_files, &before_coverage);
    let new_file_coverage = comparison_file_coverage(&after, &new_files, &after_coverage);
    let file_paths: BTreeSet<_> = old_files.keys().chain(new_files.keys()).collect();
    for path in file_paths {
        if !in_scope(path) {
            continue;
        }
        let pair = match (old_files.get(path), new_files.get(path)) {
            (Some(a), Some(b)) => Some((a, a.allocated_bytes, b.allocated_bytes)),
            (Some(a), None)
                if absent_after.contains(&a.parent_path)
                    || new_file_coverage.contains(&a.parent_path) =>
            {
                Some((a, a.allocated_bytes, 0))
            }
            (None, Some(b))
                if absent_before.contains(&b.parent_path)
                    || old_file_coverage.contains(&b.parent_path) =>
            {
                Some((b, 0, b.allocated_bytes))
            }
            _ => None,
        };
        if let Some((row, before_bytes, after_bytes)) = pair {
            // A path can change between file and directory. Preserve its
            // directory partition for descendants, and put the file endpoint
            // in that same partition rather than replacing its identity.
            if let Some(directory) = partitions.get_mut(path) {
                directory.before_bytes = directory.before_bytes.saturating_add(before_bytes);
                directory.after_bytes = directory.after_bytes.saturating_add(after_bytes);
                continue;
            }
            if Path::new(path).ancestors().skip(1).any(|parent| {
                parent
                    .to_str()
                    .is_some_and(|parent| partitions.contains_key(parent))
            }) {
                partitions.insert(
                    path.clone(),
                    DiskScanComparisonEntry {
                        path: path.clone(),
                        name: row.name.clone(),
                        parent_path: row.parent_path.clone(),
                        kind: "file".into(),
                        before_bytes,
                        after_bytes,
                        growth_bytes: 0,
                        reduction_bytes: 0,
                        net_bytes: 0,
                        detail_limited: false,
                    },
                );
            }
        }
    }
    // Lexical path order plus a prefix stack constructs a nearest-comparable
    // ancestor forest even if a bounded index omitted intermediate directories.
    // Subtract ORIGINAL child totals, never already-subtracted residuals.
    let mut ancestors = Vec::<String>::new();
    let mut deductions = HashMap::<String, (u64, u64)>::new();
    let mut ordered_partitions: Vec<_> = partitions.iter().collect();
    ordered_partitions.sort_unstable_by(|(a, _), (b, _)| Path::new(a).cmp(Path::new(b)));
    for (path, partition) in ordered_partitions {
        while ancestors
            .last()
            .is_some_and(|parent| !Path::new(path).starts_with(parent))
        {
            ancestors.pop();
        }
        if let Some(parent) = ancestors.last() {
            let deduction = deductions.entry(parent.clone()).or_default();
            deduction.0 = deduction.0.saturating_add(partition.before_bytes);
            deduction.1 = deduction.1.saturating_add(partition.after_bytes);
        }
        if partition.kind == "directory" {
            ancestors.push(path.clone());
        }
    }
    let scopes: Vec<&str> = scope
        .map(|path| vec![path.to_str().unwrap_or("")])
        .unwrap_or_else(|| current.snapshot.roots.iter().map(String::as_str).collect());
    result.limited = scopes.iter().any(|path| !partitions.contains_key(*path));
    let has_comparable = !partitions.is_empty();
    for (path, mut partition) in partitions {
        let (subtract_before, subtract_after) = deductions.get(&path).copied().unwrap_or_default();
        if subtract_before > partition.before_bytes || subtract_after > partition.after_bytes {
            // Reject inconsistent legacy/corrupt attribution instead of turning
            // a saturated subtraction into a plausible positive difference.
            result.limited = true;
            continue;
        }
        partition.before_bytes -= subtract_before;
        partition.after_bytes -= subtract_after;
        partition.growth_bytes = partition.after_bytes.saturating_sub(partition.before_bytes);
        partition.reduction_bytes = partition.before_bytes.saturating_sub(partition.after_bytes);
        partition.net_bytes = comparison_net(partition.before_bytes, partition.after_bytes);
        result.limited |=
            partition.detail_limited && (partition.before_bytes > 0 || partition.after_bytes > 0);
        result.growth_bytes = result.growth_bytes.saturating_add(partition.growth_bytes);
        result.reduction_bytes = result
            .reduction_bytes
            .saturating_add(partition.reduction_bytes);
        if partition.net_bytes != 0 {
            result.entries.push(partition);
        }
    }
    result.net_bytes = comparison_net(result.reduction_bytes, result.growth_bytes);
    result.rank_changes();
    result.status = if has_comparable {
        "ready"
    } else {
        "unavailable"
    }
    .into();
}

impl DiskScanComparison {
    pub(crate) fn rank_changes(&mut self) {
        self.entries.sort_unstable_by(|a, b| {
            b.growth_bytes
                .max(b.reduction_bytes)
                .cmp(&a.growth_bytes.max(a.reduction_bytes))
                .then(a.path.cmp(&b.path))
        });
        // For positive partitions the mixed sort key equals growth_bytes.
        // Capture them before even the native row cap can discard smaller gains.
        self.growth_leaders = self
            .entries
            .iter()
            .filter(|entry| entry.growth_bytes > 0)
            .take(10)
            .cloned()
            .collect();
        // RPC payload is bounded independently of the durable index budget. Totals
        // still cover every comparable partition, even when small rows are omitted.
        if self.entries.len() > MAX_SHALLOW_DIRECTORY_ROWS {
            self.entries.truncate(MAX_SHALLOW_DIRECTORY_ROWS);
            self.limited = true;
        }
    }
}

/// Restore an exact scope for navigation without starting, finalizing or
/// cancelling any worker. A cache miss is explicitly represented as null.
pub fn get_cached_disk_scan(
    path: Option<String>,
    allow_protected: bool,
    retain_scan_id: Option<String>,
) -> Result<Option<DiskScan>, String> {
    lookup_cached_disk_scan(path, allow_protected, retain_scan_id.as_deref(), false)
}
fn lookup_cached_disk_scan(
    path: Option<String>,
    allow_protected: bool,
    retain_scan_id: Option<&str>,
    reusable_only: bool,
) -> Result<Option<DiskScan>, String> {
    let roots = lexical_roots(path, allow_protected)?;
    let root_strings: Vec<_> = roots.iter().map(|p| string(p)).collect();
    let key = cache_key(&roots, allow_protected);
    let mut reg = registry()
        .lock()
        .map_err(|_| "Disk scan registry unavailable")?;
    let mut matching: Vec<_> = reg
        .runs
        .values()
        .filter(|run| run.allow_protected == allow_protected && run.visible_to_foreground())
        .filter_map(|run| {
            run.snapshot
                .lock()
                .ok()
                .filter(|s| {
                    s.roots == root_strings
                        && (!reusable_only
                            || reusable_snapshot(s)
                            || (s.status == "running" && !run.cancelled.load(Ordering::Relaxed)))
                })
                .map(|s| s.clone())
        })
        .collect();
    matching.sort_by_key(|s| {
        (
            reusable_only && s.status == "running",
            s.updated_at_ms,
            s.started_at_ms,
        )
    });
    if let Some(mut snapshot) = matching.pop() {
        if snapshot.status == "running" {
            snapshot.elapsed_ms = now_ms().saturating_sub(snapshot.started_at_ms);
        } else {
            snapshot.cache_hit = true;
            snapshot.cache_age_ms = now_ms().saturating_sub(snapshot.updated_at_ms);
        }
        if retain_scan_id.is_none() && !reusable_only && reusable_snapshot(&snapshot) {
            compact_tree::reopen(&mut reg, &snapshot.scan_id);
        }
        return Ok(Some(snapshot));
    }
    let eligible = |cache: &Cache| !reusable_only || reusable_snapshot(&cache.snapshot);
    let Some(cached) = reg
        .cached
        .get(&key)
        .filter(|cache| eligible(cache))
        .cloned()
        .map(ReopenedCache::from)
        .or_else(|| read_reopened_cache(&key).filter(|cache| eligible(&cache.value)))
    else {
        return Ok(None);
    };
    let run = run_from_reopened_cache(cached, allow_protected);
    let snapshot = run
        .snapshot
        .lock()
        .map_err(|_| "Disk scan unavailable")?
        .clone();
    reg.reserve_run_slot(retain_scan_id, None)?;
    reg.runs.insert(snapshot.scan_id.clone(), run);
    if retain_scan_id.is_none() {
        compact_tree::reopen(&mut reg, &snapshot.scan_id);
    }
    Ok(Some(snapshot))
}
/// Read cached directory counters in request order, without opening any of
/// the requested directories, enumerating their children or constructing views.
pub(crate) fn cached_allocations(scan: &DiskScan, paths: &[PathBuf]) -> Vec<Option<u64>> {
    let run = source_run(&scan.scan_id).ok();
    snapshot_allocations(scan, paths, run.as_deref())
}

fn snapshot_allocations(scan: &DiskScan, paths: &[PathBuf], run: Option<&Run>) -> Vec<Option<u64>> {
    let mut allocations: Vec<_> = paths
        .iter()
        .map(|p| {
            let key = p.to_str()?;
            scan.entries
                .iter()
                .chain(&scan.treemap_entries)
                .find(|row| row.path == key && row.kind == "directory")
                .map(|row| row.allocated_bytes)
        })
        .collect();
    let Some(run) = run else { return allocations };
    // Projected headers can omit small deep directories. Only decode the
    // generation-checked lazy index if a missing key might be present.
    let mut missing = paths.iter().zip(&allocations).filter_map(|(path, value)| {
        if value.is_none() {
            path.to_str()
        } else {
            None
        }
    });
    if missing.any(|key| {
        run.lazy_index
            .get()
            .is_none_or(|lazy| !lazy.locator.proves_absent(key))
    }) && ensure_resident_index(run)
    {
        if let Ok(index) = run.index.lock() {
            for (path, value) in paths.iter().zip(&mut allocations) {
                if value.is_none() {
                    *value = path
                        .to_str()
                        .and_then(|key| index.get(key))
                        .filter(|row| row.kind == "directory" && Path::new(&row.path) == path)
                        .map(|row| row.allocated_bytes);
                }
            }
        }
    }
    if allocations.contains(&None) {
        compact_tree::resident_allocations(run, paths, &mut allocations);
    }
    allocations
}

fn source_run(scan_id: &str) -> Result<Arc<Run>, String> {
    registry()
        .lock()
        .map_err(|_| "Disk scan registry unavailable")?
        .runs
        .get(scan_id)
        .cloned()
        .ok_or_else(|| "Unknown disk scan ID".into())
}
// Policy and scope membership precede any filesystem I/O, including metadata.
fn source_directory_path(run: &Run, requested: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(requested);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("Directory path must be absolute and must not contain parent traversal".into());
    }
    let path: PathBuf = path.components().collect();
    if !run.allow_protected && protected_path(&path) {
        return Err(format!("permission-required: {PERMISSION_MESSAGE}"));
    }
    if excluded(&path) {
        return Err("cloud-excluded: cloud storage is excluded".into());
    }
    let snapshot = run.snapshot.lock().map_err(|_| "Disk scan unavailable")?;
    if !snapshot.roots.iter().any(|root| path.starts_with(root)) {
        return Err("Directory path is outside the source scan roots".into());
    }
    Ok(path)
}
pub(crate) fn readable_directory(path: &Path) -> Result<(), String> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        let metadata =
            fs::symlink_metadata(&prefix).map_err(|e| format!("Cannot inspect directory: {e}"))?;
        if metadata.file_type().is_symlink() {
            return Err("Directory paths must not traverse symbolic links".into());
        }
        if placeholder(&metadata) {
            return Err("cloud-excluded: dataless placeholders are excluded".into());
        }
        if !metadata.is_dir() {
            return Err("Directory path must be a directory".into());
        }
    }
    Ok(())
}
/// Explicitly fill a missing snapshot scope, without restarting Home/Applications.
/// Exact persisted scopes are reused; a different active scan is never cancelled.
pub fn inspect_disk_directory(scan_id: String, requested: String) -> Result<DiskScan, String> {
    let source = source_run(&scan_id)?;
    let path = source_directory_path(&source, &requested)?;
    let source_roots = source
        .snapshot
        .lock()
        .map_err(|_| "Disk scan unavailable")?
        .roots
        .clone();
    let target_path = Some(string(&path));
    let mut result = match lookup_cached_disk_scan(
        target_path.clone(),
        source.allow_protected,
        Some(&scan_id),
        true,
    )? {
        Some(exact) => exact,
        None => start_disk_scan_impl(
            target_path.clone(),
            false,
            source.allow_protected,
            Some(&scan_id),
        )?,
    };
    // An old shallow cache can be upgraded once, only for a selected child
    // scope whose own layer lacks summaries. New policy results and old
    // complete layers are reusable even if deeper rows were clipped.
    let selected_child = !source_roots.iter().any(|root| path == Path::new(root));
    let legacy_missing_detail = if selected_child
        && result.status == "complete"
        && result.index_policy_version < INDEX_POLICY_VERSION
    {
        let candidate = source_run(&result.scan_id)?;
        match snapshot_view(&candidate, &string(&path)) {
            Ok(view) => !view.view_detail_complete,
            Err(error) => error.starts_with("not-indexed:"),
        }
    } else {
        false
    };
    if legacy_missing_detail || !(result.status == "running" || reusable_snapshot(&result)) {
        result = start_disk_scan_impl(target_path, true, source.allow_protected, Some(&scan_id))?;
    }
    if result.scan_id != scan_id {
        let target = source_run(&result.scan_id)?;
        let mut snapshot = target
            .snapshot
            .lock()
            .map_err(|_| "Disk scan unavailable")?;
        snapshot.source_scan_id = Some(scan_id);
        snapshot.source_roots = Some(source_roots);
        snapshot.cache_hit |= result.cache_hit;
        if snapshot.cache_hit {
            snapshot.cache_age_ms = now_ms().saturating_sub(snapshot.updated_at_ms);
        }
        result = snapshot.clone();
    }
    Ok(result)
}
/// Enumerate names in the selected layer only. A bounded ordered window avoids
/// retaining all files in memory or adding them to the persistent scan cache.
pub fn list_disk_directory(
    scan_id: String,
    requested: String,
    after_path: Option<String>,
    limit: Option<usize>,
) -> Result<DiskDirectoryPage, String> {
    let run = source_run(&scan_id)?;
    directory_page(
        &run,
        &requested,
        after_path.as_deref(),
        limit.unwrap_or(200),
    )
}
fn directory_page(
    run: &Run,
    requested: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<DiskDirectoryPage, String> {
    let path = source_directory_path(run, requested)?;
    let limit = limit.clamp(1, MAX_DIRECTORY_PAGE);
    if let Some(after) = after {
        let cursor = Path::new(after);
        if cursor.parent() != Some(path.as_path())
            || cursor
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(
                "Directory cursor must identify a direct child of the selected directory".into(),
            );
        }
    }
    readable_directory(&path)?;
    let mut reader = DirectoryFrame::open_layer(&path, source_device(run, &path)?)
        .map_err(|e| format!("Cannot list directory: {e}"))?;
    directory_page_from_reader(run, &path, after, limit, &mut reader)
}
fn directory_page_from_reader(
    run: &Run,
    path: &Path,
    after: Option<&str>,
    limit: usize,
    reader: &mut DirectoryFrame,
) -> Result<DiskDirectoryPage, String> {
    directory_window(run, path, after, 0, limit, reader)
}

/// MCP uses numeric offsets. Select names in one pass and stat only the page.
pub(crate) fn agent_directory_page(
    scan_id: &str,
    requested: &str,
    offset: usize,
    limit: usize,
) -> Result<DiskDirectoryPage, String> {
    let run = source_run(scan_id)?;
    let path = source_directory_path(&run, requested)?;
    readable_directory(&path)?;
    let mut reader = DirectoryFrame::open_layer(&path, source_device(&run, &path)?)
        .map_err(|e| format!("Cannot list directory: {e}"))?;
    directory_window(
        &run,
        &path,
        None,
        offset.min(1_000_000),
        limit.clamp(1, 50),
        &mut reader,
    )
}

fn directory_window(
    run: &Run,
    path: &Path,
    after: Option<&str>,
    offset: usize,
    limit: usize,
    reader: &mut DirectoryFrame,
) -> Result<DiskDirectoryPage, String> {
    let limit = offset + limit;
    let mut names = BTreeSet::<std::ffi::OsString>::new();
    let mut issues = Vec::new();
    let after_name = after.and_then(|after| Path::new(after).file_name());
    while let Some(child) = reader.reader.next_child() {
        match child {
            Ok(child) => {
                // All candidates have the same parent, so order by the borrowed
                // component. Don't allocate paths or stat entries outside the page.
                let name: &std::ffi::OsStr = child.name.as_ref();
                if after_name.is_some_and(|after| name <= after)
                    || (names.len() > limit
                        && names.last().is_some_and(|last| name >= last.as_os_str()))
                {
                    continue;
                }
                names.insert(child.name.into_owned());
                if names.len() > limit + 1 {
                    names.pop_last();
                }
            }
            Err(error) if issues.len() < MAX_ISSUES => issues.push(DiskIssue {
                path: string(path),
                kind: "unreadable".into(),
                message: error.to_string(),
            }),
            Err(_) => {}
        }
    }
    let has_more = names.len() > limit;
    if has_more {
        names.pop_last();
    }
    let next_after_path = has_more
        .then(|| names.last().map(|name| string(&path.join(name))))
        .flatten();
    let parent_path = string(path);
    let slash = if parent_path.ends_with('/') { "" } else { "/" };
    let home = (!run.allow_protected).then(home).and_then(Result::ok);
    let rules = ChildRules::new(path, run.allow_protected, home.as_deref());
    #[cfg(target_os = "macos")]
    let fd = reader.raw_fd();
    let inspect = |name: &std::ffi::OsStr| {
        let excluded = rules.denies(name, || {
            home.as_deref()
                .is_none_or(|home| protected_path_with_home(&path.join(name), home))
        }) || (rules.cloud_boundary
            && (name == "CloudStorage" || name == "Mobile Documents"));
        (!excluded).then(|| {
            #[cfg(target_os = "macos")]
            {
                bulk::stat_relative(fd, name)
            }
            #[cfg(not(target_os = "macos"))]
            {
                reader.child_metadata(name)
            }
        })
    };
    let names: Vec<_> = names.into_iter().skip(offset).collect();
    let inspect_names =
        |names: &[std::ffi::OsString]| names.iter().map(|name| inspect(name)).collect::<Vec<_>>();
    #[cfg(target_os = "macos")]
    let metadata = if names.len() >= MAX_DIRECTORY_PAGE / 2 {
        // Only the fd crosses threads, not the directory cursor. Limit this
        // to one helper for large pages and collect in lexical order.
        let (left, right) = names.split_at(names.len() / 2);
        std::thread::scope(|scope| {
            match std::thread::Builder::new().spawn_scoped(scope, || inspect_names(right)) {
                Ok(task) => {
                    let mut result = inspect_names(left);
                    result.extend(task.join().expect("listing metadata worker panicked"));
                    result
                }
                Err(_) => inspect_names(&names),
            }
        })
    } else {
        inspect_names(&names)
    };
    #[cfg(not(target_os = "macos"))]
    let metadata = inspect_names(&names);
    let mut entries = Vec::with_capacity(names.len());
    for (name, metadata) in names.into_iter().zip(metadata) {
        let is_app = Path::new(&name).extension().is_some_and(|e| e == "app");
        let name = name
            .into_string()
            .unwrap_or_else(|name| name.to_string_lossy().into_owned());
        let mut child = String::with_capacity(parent_path.len() + slash.len() + name.len());
        child.push_str(&parent_path);
        child.push_str(slash);
        child.push_str(&name);
        let mut item = DiskDirectoryItem {
            path: child,
            name,
            parent_path: parent_path.clone(),
            kind: String::new(),
            allocated_bytes: None,
            logical_bytes: None,
            measurement: String::new(),
            complete: false,
            hard_link_identity: None,
        };
        let (kind, measurement) = match metadata {
            None => ("unknown", "excluded"),
            Some(Ok(meta)) if meta.dataless => ("unknown", "excluded"),
            Some(Ok(meta)) if meta.symlink => ("symlink", "excluded"),
            Some(Ok(meta)) if meta.directory => {
                (if is_app { "application" } else { "directory" }, "unknown")
            }
            Some(Ok(meta)) => {
                item.complete = true;
                item.allocated_bytes = Some(meta.allocated);
                item.logical_bytes = Some(meta.logical);
                if meta.links > 1 {
                    item.hard_link_identity = Some(format!("{}:{}", meta.device, meta.inode));
                }
                ("file", "file")
            }
            Some(Err(error)) => {
                if issues.len() < MAX_ISSUES {
                    issues.push(DiskIssue {
                        path: item.path.clone(),
                        kind: "unreadable".into(),
                        message: error.to_string(),
                    });
                }
                ("unknown", "unknown")
            }
        };
        item.kind = kind.into();
        item.measurement = measurement.into();
        entries.push(item);
    }
    let apply_summary = |item: &mut DiskDirectoryItem, row: &DiskEntry| {
        item.allocated_bytes = Some(row.allocated_bytes);
        item.logical_bytes = Some(row.logical_bytes);
        item.measurement = "summary".into();
        item.complete = row.complete;
    };
    let mut unresolved = Vec::new();
    let (scan_id, source_updated_at_ms) = {
        let snapshot = run.snapshot.lock().map_err(|_| "Disk scan unavailable")?;
        let mut summaries = HashMap::new();
        for row in snapshot.entries.iter().filter(|row| row.kind != "file") {
            summaries.entry(row.path.as_str()).or_insert(row);
        }
        for item in entries
            .iter_mut()
            .filter(|item| matches!(item.kind.as_str(), "directory" | "application"))
        {
            if let Some(row) = summaries
                .get(item.path.as_str())
                .filter(|row| row.complete || row.directory_count > 0)
            {
                apply_summary(item, row);
            } else {
                unresolved.push(item);
            }
        }
        (snapshot.scan_id.clone(), snapshot.updated_at_ms)
    };
    if !unresolved.is_empty() {
        if let Some(rows) = compact_tree::layer(run, Path::new(&parent_path)) {
            unresolved.retain_mut(|item| {
                if let Some(row) = rows.get(&item.path) {
                    apply_summary(item, row);
                    false
                } else {
                    true
                }
            });
        }
    }
    if !unresolved.is_empty() && ensure_resident_index(run) {
        let index = run
            .index
            .lock()
            .map_err(|_| "Disk scan index unavailable")?;
        for item in unresolved {
            if let Some(row) = index.get(&item.path) {
                apply_summary(item, row);
            }
        }
    }
    Ok(DiskDirectoryPage {
        scan_id, path: parent_path, source_updated_at_ms,
        listed_at_ms: now_ms(), entries, has_more, next_after_path, issues,
        scope_note: "Current directory names and file metadata only; no recursive scan or content reads. Directory sizes are snapshot summaries and missing sizes are unknown. File bytes are inode sizes before source-scan hard-link attribution; shared hardLinkIdentity values must not be summed twice. Pages reflect the live directory and may change between requests.".into(),
    })
}
fn source_device(run: &Run, path: &Path) -> Result<Option<u64>, String> {
    #[cfg(unix)]
    {
        let roots = run
            .snapshot
            .lock()
            .map_err(|_| "Disk scan unavailable")?
            .roots
            .clone();
        let root = roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.len())
            .ok_or("Directory path is outside the source scan roots")?;
        Ok(Some(
            fs::symlink_metadata(root).map_err(|e| e.to_string())?.dev(),
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = (run, path);
        Ok(None)
    }
}

fn validate_inspection_target(run: &Run, path: &Path) -> Result<(), String> {
    readable_directory(path)?;
    #[cfg(unix)]
    if source_device(run, path)?
        .is_some_and(|device| fs::symlink_metadata(path).is_ok_and(|meta| meta.dev() != device))
    {
        return Err("mount-excluded: directory is on a different filesystem".into());
    }
    Ok(())
}

/// Browse a source snapshot without probing paths or changing the source run.
pub fn get_disk_scan_view(scan_id: String, path: String) -> Result<DiskScan, String> {
    let run = source_run(&scan_id)?;
    let requested = source_directory_path(&run, &path)?;
    if let Some(view) = compact_tree::view(&run, &requested) {
        return view;
    }
    let sqlite_first = lazy_snapshot_must_fall_back(&run, &requested)?;
    let attempted = if sqlite_first {
        match sqlite_snapshot_view(&run, &requested) {
            Some(Ok(view)) => return Ok(view),
            other => other,
        }
    } else {
        None
    };
    let result = resident_snapshot_view(&run, &requested);
    let incomplete = match &result {
        Ok(view) => !view.view_detail_complete,
        Err(error) => error.starts_with("not-indexed:"),
    };
    if incomplete {
        let fallback = if sqlite_first {
            attempted
        } else {
            sqlite_snapshot_view(&run, &requested)
        };
        return fallback.unwrap_or(result);
    }
    result
}

fn lazy_snapshot_must_fall_back(run: &Run, requested: &Path) -> Result<bool, String> {
    let Some(lazy) = run.lazy_index.get() else {
        return Ok(false);
    };
    let path = string(requested);
    let pending = match lazy.state.try_lock() {
        Ok(state) => *state == LazyIndexState::Pending,
        // A resident load is still in flight. A negative proof lets this
        // request take the SQLite path without waiting for that decode.
        Err(std::sync::TryLockError::WouldBlock) => true,
        Err(std::sync::TryLockError::Poisoned(_)) => false,
    };
    if !pending || !lazy.locator.proves_absent(&path) {
        return Ok(false);
    }
    let snapshot = run.snapshot.lock().map_err(|_| "Disk scan unavailable")?;
    // A missing resident row is not enough if the header can supply its own
    // summary or the normal view would report a recorded policy exclusion.
    // Leave those paths, including ordinary shallow views, resident-first.
    Ok(!snapshot
        .entries
        .iter()
        .any(|row| row.kind != "file" && row.path == path)
        && snapshot_view_exclusion(&snapshot, requested).is_none())
}

fn sqlite_snapshot_view(run: &Run, requested: &Path) -> Option<Result<DiskScan, String>> {
    let (roots, generation) = {
        let snapshot = match run.snapshot.lock() {
            Ok(snapshot) => snapshot,
            Err(_) => return Some(Err("Disk scan unavailable".into())),
        };
        if snapshot.status != "complete"
            || snapshot.freshness == "partial"
            || snapshot.index_policy_version != INDEX_POLICY_VERSION
        {
            return None;
        }
        (
            snapshot.roots.iter().map(PathBuf::from).collect::<Vec<_>>(),
            snapshot.scan_id.clone(),
        )
    };
    let key = cache_key(&roots, run.allow_protected);
    let db = cache_file(&key)?.with_extension("index.sqlite");
    let layer = incremental::cached_layer(
        &db,
        &format!("{INDEX_POLICY_VERSION}\n{key}"),
        &roots,
        run.allow_protected,
        configured_cache_limit() * MIB / 2,
        &generation,
        requested,
    )
    .ok()??;
    let complete = layer.detail_complete;
    let mut rows: DirectoryIndex = layer
        .entries
        .into_iter()
        .chain(layer.treemap_directories)
        .map(|row| (row.path.clone(), row))
        .collect();
    rows.insert(layer.summary.path.clone(), layer.summary);
    Some((|| {
        let snapshot = run.snapshot.lock().map_err(|_| "Disk scan unavailable")?;
        let mut view = snapshot_view_rows(&snapshot, requested, &rows.into(), false)?;
        view.view_detail_complete &= complete;
        view.cache_hit = true;
        view.cache_age_ms = now_ms().saturating_sub(view.updated_at_ms);
        Ok(view)
    })())
}

fn snapshot_view(run: &Run, requested: &str) -> Result<DiskScan, String> {
    let path = source_directory_path(run, requested)?;
    resident_snapshot_view(run, &path)
}

fn resident_snapshot_view(run: &Run, path: &Path) -> Result<DiskScan, String> {
    let indexed = ensure_resident_index(run);
    let snapshot = run.snapshot.lock().map_err(|_| "Disk scan unavailable")?;
    let index = run
        .index
        .lock()
        .map_err(|_| "Disk scan index unavailable")?;
    let mut view = snapshot_view_rows(
        &snapshot,
        path,
        &index,
        run.cancelled.load(Ordering::Relaxed),
    )?;
    view.view_detail_complete &= indexed;
    Ok(view)
}
/// Select display detail from a single measurement, never from live metadata.
/// Missing ancestors reject a candidate instead of implying a different parent.
fn treemap_extra_rows<'a>(
    roots: &[String],
    base: &[DiskEntry],
    candidates: impl Iterator<Item = &'a DiskEntry>,
) -> Vec<DiskEntry> {
    let root_for = |path: &Path| {
        roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.len())
    };
    let eligible = |row: &&DiskEntry| {
        let path = Path::new(&row.path);
        row.allocated_bytes > 0
            && !path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            && root_for(path).is_some_and(|root| {
                path.strip_prefix(root)
                    .is_ok_and(|relative| (1..=3).contains(&relative.components().count()))
            })
    };
    let mut available: HashMap<&str, &DiskEntry> = candidates
        .filter(eligible)
        .map(|row| (row.path.as_str(), row))
        .collect();
    available.extend(
        base.iter()
            .filter(eligible)
            .map(|row| (row.path.as_str(), row)),
    );
    let existing: HashSet<_> = base.iter().map(|row| row.path.as_str()).collect();
    let mut ordered: Vec<_> = available
        .values()
        .copied()
        .filter(|row| !existing.contains(row.path.as_str()))
        .collect();
    ordered.sort_unstable_by(|a, b| {
        b.allocated_bytes
            .cmp(&a.allocated_bytes)
            .then(a.path.cmp(&b.path))
    });
    let mut admitted = HashSet::<&str>::new();
    let mut result = Vec::new();
    let mut used_bytes = 0usize;
    for row in ordered {
        if admitted.contains(row.path.as_str()) {
            continue;
        }
        let root = Path::new(root_for(Path::new(&row.path)).unwrap());
        let mut pending = Vec::new();
        let mut cursor = Path::new(&row.path);
        let mut connected = true;
        while cursor != root {
            let Some(ancestor) = cursor
                .to_str()
                .and_then(|path| available.get(path))
                .copied()
            else {
                connected = false;
                break;
            };
            if ancestor.allocated_bytes == 0
                || (cursor != Path::new(&row.path) && ancestor.kind == "file")
            {
                connected = false;
                break;
            }
            if !existing.contains(ancestor.path.as_str())
                && !admitted.contains(ancestor.path.as_str())
            {
                pending.push(ancestor);
            }
            let Some(parent) = cursor.parent() else {
                connected = false;
                break;
            };
            if Some(ancestor.parent_path.as_str()) != parent.to_str() {
                connected = false;
                break;
            }
            cursor = parent;
        }
        let cost = pending.iter().map(|row| entry_bytes(row)).sum::<usize>();
        if !connected
            || result.len() + pending.len() > MAX_TREEMAP_ROWS
            || cost > MAX_TREEMAP_BYTES.saturating_sub(used_bytes)
        {
            continue;
        }
        used_bytes += cost;
        for entry in pending.into_iter().rev() {
            admitted.insert(entry.path.as_str());
            result.push(entry.clone());
        }
    }
    result.sort_unstable_by(|a, b| {
        b.allocated_bytes
            .cmp(&a.allocated_bytes)
            .then(a.path.cmp(&b.path))
    });
    result
}
fn treemap_projection(
    snapshot: &DiskScan,
    index: &DirectoryIndex,
    samples: &[DiskEntry],
) -> Vec<DiskEntry> {
    if snapshot.status != "complete" {
        return Vec::new();
    }
    treemap_extra_rows(
        &snapshot.roots,
        &snapshot.entries,
        index.values().chain(samples.iter()),
    )
}

fn snapshot_view_exclusion<'a>(source: &'a DiskScan, path: &Path) -> Option<&'a DiskIssue> {
    source.issues.iter().find(|issue| {
        !issue.path.is_empty()
            && path.starts_with(&issue.path)
            && matches!(
                issue.kind.as_str(),
                "permission-excluded" | "cloud-excluded" | "mount-excluded" | "unreadable"
            )
    })
}

fn snapshot_view_rows<'a>(
    source: &'a DiskScan,
    path: &Path,
    index: &'a ResidentDirectoryIndex,
    cancelled: bool,
) -> Result<DiskScan, String> {
    let path_string = string(path);
    // During traversal a source-root index row has only its own inode. Live shallow
    // rows carry newer cumulative totals and also cover jobs still being scanned.
    let mut directory_rows: HashMap<&str, &DiskEntry> = source
        .entries
        .iter()
        .filter(|e| e.kind != "file" && (e.path == path_string || e.parent_path == path_string))
        .map(|e| (e.path.as_str(), e))
        .collect();
    let mut add_directory = |row: &'a DiskEntry| {
        if !source.roots.contains(&row.path) || !directory_rows.contains_key(row.path.as_str()) {
            directory_rows.insert(&row.path, row);
        }
    };
    // Legacy object-form caches can carry a map key distinct from the row's
    // displayed path. Preserve their original value-based lookup semantics.
    let canonical_keys = index.adjacency().noncanonical_keys == 0;
    if canonical_keys {
        index
            .get(&path_string)
            .into_iter()
            .chain(index.children(&path_string))
            .for_each(&mut add_directory);
    } else {
        index
            .values()
            .filter(|row| row.path == path_string || row.parent_path == path_string)
            .for_each(&mut add_directory);
    }
    let Some(&summary) = directory_rows.get(path_string.as_str()) else {
        if let Some(issue) = snapshot_view_exclusion(source, path) {
            let kind = if issue.kind == "permission-excluded" {
                "permission-required"
            } else {
                &issue.kind
            };
            return Err(format!("{kind}: {}", issue.message));
        }
        return Err("not-indexed: directory is not recorded in this snapshot; scan this directory to inspect it".into());
    };
    // Each child row's count includes that child's own inode and its disjoint
    // descendant tree. Missing deeper rows do not change a retained child
    // summary, while a missing immediate child necessarily leaves a deficit.
    let represented_directories = directory_rows
        .values()
        .filter(|row| row.parent_path == path_string)
        .fold(1u64, |sum, child| sum.saturating_add(child.directory_count));
    let indexed_finished =
        !source.roots.iter().any(|root| root == &path_string) && index.contains_key(&path_string);
    let scope_finished = source.status == "complete"
        || (source.status == "running" && indexed_finished && !cancelled);
    let child_paths: HashSet<_> = directory_rows
        .values()
        .filter(|row| row.parent_path == path_string)
        .map(|row| row.path.as_str())
        .collect();
    let mut grandchildren = child_paths
        .into_iter()
        .flat_map(|parent| index.children(parent))
        .collect::<Vec<_>>();
    grandchildren.sort_unstable_by(|a, b| {
        b.allocated_bytes
            .cmp(&a.allocated_bytes)
            .then(a.path.cmp(&b.path))
    });
    let mut entries: Vec<_> = directory_rows.into_values().cloned().collect();
    entries.extend(
        grandchildren
            .into_iter()
            .take(MAX_SHALLOW_DIRECTORY_ROWS)
            .cloned(),
    );
    // These are the source snapshot's bounded largest-file samples, never a full file list.
    entries.extend(
        source
            .entries
            .iter()
            .filter(|e| e.kind == "file" && e.parent_path == path_string)
            .cloned(),
    );
    entries.sort_by_key(|e| std::cmp::Reverse(e.allocated_bytes));
    let roots = vec![path_string.clone()];
    let treemap_entries = if source.status == "complete" {
        let samples = source.entries.iter().filter(|row| row.kind == "file");
        if canonical_keys {
            let candidates = local_treemap_directories(index, &path_string, &entries);
            treemap_extra_rows(&roots, &entries, candidates.into_iter().chain(samples))
        } else {
            treemap_extra_rows(&roots, &entries, index.values().chain(samples))
        }
    } else {
        vec![]
    };
    // Construct the selected view without cloning either source row vector.
    Ok(DiskScan {
        scan_id: source.scan_id.clone(),
        status: source.status.clone(),
        roots,
        started_at_ms: source.started_at_ms,
        updated_at_ms: source.updated_at_ms,
        elapsed_ms: if source.status == "running" {
            now_ms().saturating_sub(source.started_at_ms)
        } else {
            source.elapsed_ms
        },
        scanned_files: summary.file_count,
        scanned_directories: summary.directory_count,
        allocated_bytes: summary.allocated_bytes,
        logical_bytes: summary.logical_bytes,
        current_path: source.current_path.clone(),
        entries,
        treemap_entries,
        applications: source.applications.clone(),
        application_copies_truncated: source.application_copies_truncated,
        application_inventory_complete: source.application_inventory_complete,
        issues: source
            .issues
            .iter()
            .filter(|i| Path::new(&i.path).starts_with(path))
            .cloned()
            .collect(),
        issue_count: source.issue_count,
        cache_hit: source.cache_hit,
        cache_age_ms: if source.cache_hit {
            now_ms().saturating_sub(source.updated_at_ms)
        } else {
            source.cache_age_ms
        },
        coverage_complete: summary.complete
            && matches!(source.status.as_str(), "running" | "complete"),
        scope_note: source.scope_note.clone(),
        source_roots: Some(
            source
                .source_roots
                .as_ref()
                .unwrap_or(&source.roots)
                .clone(),
        ),
        view_path: Some(path_string),
        view_detail_complete: scope_finished && summary.directory_count == represented_directories,
        index_policy_version: source.index_policy_version,
        source_scan_id: source.source_scan_id.clone(),
        scan_method: source.scan_method.clone(),
        freshness: source.freshness.clone(),
        history_save_failed: source.history_save_failed,
        fallback_reason: source.fallback_reason.clone(),
    })
}

fn local_treemap_directories<'a>(
    index: &'a ResidentDirectoryIndex,
    root: &'a str,
    base: &'a [DiskEntry],
) -> Vec<&'a DiskEntry> {
    let mut candidates = Vec::new();
    let mut base_children: HashMap<&str, Vec<&str>> = HashMap::new();
    // Live shallow rows can supply an ancestor that was clipped from the index.
    for row in base.iter().filter(|row| row.kind != "file") {
        base_children
            .entry(&row.parent_path)
            .or_default()
            .push(&row.path);
    }
    let mut parents = HashSet::from([root]);
    for depth in 1..=3 {
        let mut next = HashSet::new();
        for parent in parents {
            for child in index.children(parent) {
                candidates.push(child);
                if depth < 3 {
                    next.insert(child.path.as_str());
                }
            }
            if depth < 3 {
                next.extend(base_children.get(parent).into_iter().flatten().copied());
            }
        }
        parents = next;
    }
    candidates
}
pub fn cancel_disk_scan(scan_id: String) -> Result<DiskScan, String> {
    let run = registry()
        .lock()
        .map_err(|_| "Disk scan registry unavailable")?
        .runs
        .get(&scan_id)
        .cloned()
        .ok_or("Unknown disk scan ID")?;
    let key = {
        let snapshot = run.snapshot.lock().map_err(|_| "Disk scan unavailable")?;
        if snapshot.status != "running" {
            drop(snapshot);
            return get_disk_scan(scan_id);
        }
        run.cancelled.store(true, Ordering::Relaxed);
        cache_key(
            &snapshot.roots.iter().map(PathBuf::from).collect::<Vec<_>>(),
            run.allow_protected,
        )
    };
    // A normal app exit can stop the core before the periodic writer gets another turn.
    // Save current shallow progress synchronously, independently of the last-good file.
    write_cache(&key, &run, true);
    get_disk_scan(scan_id)
}
fn issue(s: &mut DiskScan, path: &Path, kind: &str, message: String) {
    s.issue_count += 1;
    if s.issues.len() < MAX_ISSUES {
        s.issues.push(DiskIssue {
            path: string(path),
            kind: kind.into(),
            message,
        });
    }
}
fn allocated(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        meta.blocks().saturating_mul(512)
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}
pub(crate) fn placeholder(meta: &fs::Metadata) -> bool {
    #[cfg(target_os = "macos")]
    {
        meta.st_flags() & 0x40000000 != 0
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = meta;
        false
    }
}
fn internal_cache_paths() -> &'static [PathBuf] {
    static CACHE_PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    CACHE_PATHS.get_or_init(|| {
        let Some(cache) = cache_directory() else {
            return Vec::new();
        };
        let mut paths = vec![cache.clone()];
        #[cfg(target_os = "macos")]
        if let Ok(relative) = cache.strip_prefix("/") {
            let physical = Path::new("/System/Volumes/Data").join(relative);
            if fs::symlink_metadata(&cache)
                .ok()
                .zip(fs::symlink_metadata(&physical).ok())
                .is_some_and(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
            {
                paths.push(physical);
            }
        }
        paths
    })
}
fn internal_cache_path(path: &Path) -> bool {
    internal_cache_paths()
        .iter()
        .any(|cache| path.starts_with(cache))
}
pub(crate) fn excluded(path: &Path) -> bool {
    let mut previous = false;
    for component in path.components() {
        if previous
            && (component.as_os_str() == "CloudStorage"
                || component.as_os_str() == "Mobile Documents")
        {
            return true;
        }
        previous = component.as_os_str() == "Library";
    }
    false
}

// Descendants are visited only after their parent passed `excluded`. Checking
// the new boundary avoids rescanning every ancestor for every leaf in deep trees.
#[cfg(test)]
fn excluded_child(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "Library")
        && path
            .file_name()
            .is_some_and(|name| name == "CloudStorage" || name == "Mobile Documents")
}

fn new_entry(path: &Path, directory: bool) -> DiskEntry {
    DiskEntry {
        path: string(path),
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| string(path)),
        parent_path: path.parent().map(string).unwrap_or_default(),
        kind: if directory && path.extension().is_some_and(|s| s == "app") {
            "application"
        } else if directory {
            "directory"
        } else {
            "file"
        }
        .into(),
        allocated_bytes: 0,
        logical_bytes: 0,
        file_count: 0,
        directory_count: 0,
        complete: false,
    }
}
#[derive(Default)]
struct Progress {
    files: u64,
    dirs: u64,
    bytes: u64,
    logical: u64,
    rows: BTreeMap<PathBuf, DiskEntry>,
    row_bytes: usize,
    shallow_limited: bool,
    largest: Vec<DiskEntry>,
    largest_floor: Option<u64>,
    issues: Vec<DiskIssue>,
    issue_count: u64,
    current: PathBuf,
    root: PathBuf,
    root_is_home: bool,
    user_applications: Option<PathBuf>,
    app_candidates: Vec<DiskApplication>,
    completed: DirectoryIndex,
    file_details: Vec<(PathBuf, u64, u64)>,
    file_detail_bytes: usize,
}
fn entry_bytes(row: &DiskEntry) -> usize {
    row.path.len() + row.name.len() + row.parent_path.len() + row.kind.len() + 192
}
fn retain_shallow(p: &mut Progress, path: &Path, row: DiskEntry) {
    if let Some(existing) = p.rows.get_mut(path) {
        *existing = row;
        return;
    }
    let bytes = entry_bytes(&row);
    if p.rows.len() >= MAX_SHALLOW_DIRECTORY_ROWS
        || p.row_bytes.saturating_add(bytes) > MAX_SHALLOW_BYTES
    {
        p.shallow_limited = true;
        return;
    }
    p.row_bytes += bytes;
    p.rows.insert(path.to_path_buf(), row);
}
fn flush(run: &Run, p: &mut Progress) {
    flush_file_details(run, p);
    if let Ok(mut s) = run.snapshot.lock() {
        if !p.app_candidates.is_empty() {
            let is_installed = |app: &DiskApplication| {
                installed_application(Path::new(&app.path), p.user_applications.as_deref())
            };
            let installed = s
                .applications
                .iter()
                .filter(|app| is_installed(app))
                .count();
            let mut remaining = [
                MAX_APPLICATIONS.saturating_sub(s.applications.len() - installed),
                MAX_APPLICATIONS.saturating_sub(installed),
            ];
            for app in p.app_candidates.drain(..) {
                let installed = is_installed(&app);
                let allowance = &mut remaining[usize::from(installed)];
                if *allowance > 0 {
                    *allowance -= 1;
                    s.applications.push(app);
                } else if !installed {
                    s.application_copies_truncated = true;
                }
            }
        }
        if !p.completed.is_empty() {
            if let Ok(mut index) = run.index.lock() {
                index.extend(p.completed.drain());
            }
        }
        s.scanned_files += p.files;
        s.scanned_directories += p.dirs;
        s.allocated_bytes += p.bytes;
        s.logical_bytes += p.logical;
        if let Some(row) = s.entries.iter_mut().find(|e| e.path == string(&p.root)) {
            row.allocated_bytes += p.bytes;
            row.logical_bytes += p.logical;
            row.file_count += p.files;
            row.directory_count += p.dirs;
        }
        s.current_path = string(&p.current);
        s.updated_at_ms = now_ms();
        s.elapsed_ms = s.updated_at_ms.saturating_sub(s.started_at_ms);
        s.issue_count += p.issue_count;
        for i in p.issues.drain(..) {
            if s.issues.len() < MAX_ISSUES {
                s.issues.push(i);
            }
        }
        let include_files = !p.largest.is_empty() && {
            let mut files = s.entries.iter().rev().take_while(|e| e.kind == "file");
            let smallest = files.next();
            let full = files.count() + usize::from(smallest.is_some()) >= MAX_LARGE_FILES;
            if full {
                p.largest_floor = smallest.map(|row| row.allocated_bytes);
            }
            !full || smallest.is_none_or(|e| p.largest[0].allocated_bytes > e.allocated_bytes)
        };
        if !include_files {
            p.largest.clear();
        }
        if p.rows.is_empty() && !p.shallow_limited && !include_files {
            p.files = 0;
            p.dirs = 0;
            p.bytes = 0;
            p.logical = 0;
            return;
        }
        let mut indexes: HashMap<String, usize> = s
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.path.clone(), i))
            .collect();
        let mut directory_rows = s.entries.iter().filter(|e| e.kind != "file").count();
        let mut directory_bytes: usize = s
            .entries
            .iter()
            .filter(|e| e.kind != "file")
            .map(entry_bytes)
            .sum();
        let mut shallow_limited = p.shallow_limited;
        for row in p.rows.values_mut() {
            if let Some(index) = indexes.get(&row.path) {
                s.entries[*index] = row.clone();
            } else if directory_rows < MAX_SHALLOW_DIRECTORY_ROWS
                && directory_bytes.saturating_add(entry_bytes(row)) <= MAX_SHALLOW_BYTES
            {
                directory_rows += 1;
                directory_bytes += entry_bytes(row);
                indexes.insert(row.path.clone(), s.entries.len());
                s.entries.push(row.clone());
            } else {
                shallow_limited = true;
            }
        }
        if shallow_limited && !run.shallow_limited.swap(true, Ordering::Relaxed) {
            issue(&mut s, Path::new(""), "summary-limit",
                "Live directory summaries are bounded; scanning and totals continue for the full scope. Browse the directory index for further detail.".into());
        }
        for row in p.largest.drain(..) {
            if !indexes.contains_key(&row.path) {
                indexes.insert(row.path.clone(), s.entries.len());
                s.entries.push(row);
            }
        }
        let mut file_rows: Vec<_> = s
            .entries
            .iter()
            .filter(|e| e.kind == "file")
            .cloned()
            .collect();
        file_rows.sort_by_key(|e| std::cmp::Reverse(e.allocated_bytes));
        file_rows.truncate(MAX_LARGE_FILES);
        if file_rows.len() == MAX_LARGE_FILES {
            p.largest_floor = file_rows.last().map(|row| row.allocated_bytes);
        }
        s.entries.retain(|e| e.kind != "file");
        s.entries.extend(file_rows);
    }
    p.files = 0;
    p.dirs = 0;
    p.bytes = 0;
    p.logical = 0;
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct InventoryMeta {
    directory: bool,
    symlink: bool,
    allocated: u64,
    logical: u64,
    device: u64,
    inode: u64,
    links: u64,
    dataless: bool,
    mount: bool,
}
impl InventoryMeta {
    #[cfg(any(test, not(target_os = "macos")))]
    fn read(path: &Path) -> std::io::Result<Self> {
        Self::read_with_budget(path, None)
    }
    fn read_with_budget(path: &Path, budget: Option<&Arc<ScanBudget>>) -> std::io::Result<Self> {
        #[cfg(target_os = "macos")]
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            return DirectoryFrame::open_with_slot(
                parent,
                false,
                None,
                budget.map(ScanBudget::reserved_slot),
            )?
            .child_metadata(name);
        }
        let _ = budget;
        let m = fs::symlink_metadata(path)?;
        Ok(Self::from_metadata(&m))
    }
    fn from_metadata(m: &fs::Metadata) -> Self {
        Self {
            directory: m.is_dir(),
            symlink: m.file_type().is_symlink(),
            allocated: allocated(m),
            logical: if m.is_dir() { 0 } else { m.len() },
            #[cfg(unix)]
            device: m.dev(),
            #[cfg(not(unix))]
            device: 0,
            #[cfg(unix)]
            inode: m.ino(),
            #[cfg(not(unix))]
            inode: 0,
            #[cfg(unix)]
            links: m.nlink(),
            #[cfg(not(unix))]
            links: 1,
            dataless: placeholder(m),
            mount: false,
        }
    }
}
#[cfg(all(test, target_os = "macos"))]
struct InventoryNode {
    path: PathBuf,
    metadata: Option<InventoryMeta>,
    error: Option<String>,
}
struct InventoryChild<'a> {
    name: std::borrow::Cow<'a, std::ffi::OsStr>,
    metadata: Option<InventoryMeta>,
    error: Option<std::io::Error>,
}
#[cfg(all(test, target_os = "macos"))]
impl InventoryChild<'_> {
    fn owned(self, parent: &Path) -> InventoryNode {
        InventoryNode {
            path: parent.join(self.name),
            metadata: self.metadata,
            error: self.error.map(|error| error.to_string()),
        }
    }
}
// A queued job pins only its containing directory. Readers never cross
// threads, and each worker opens an independent cursor relative to this anchor.
#[cfg(target_os = "macos")]
#[derive(Clone)]
struct DescriptorAnchor(Arc<PinnedDirectory>);
#[cfg(target_os = "macos")]
struct PinnedDirectory {
    file: fs::File,
    _slot: Option<OpenSlot>,
}
struct ScanJob {
    root_index: usize,
    path: PathBuf,
    metadata: InventoryMeta,
    root_device: u64,
    depth: usize,
    split_parent: Option<Arc<SplitParent>>,
    #[cfg(target_os = "macos")]
    parent: DescriptorAnchor,
}
struct DirectoryFrame {
    path: PathBuf,
    reader: DirectoryReader,
    compact_id: Option<u32>,
    dense_mark: compact_tree::DenseMark,
    inventory: Option<incremental::Layer>,
    slot: Option<OpenSlot>,
}
enum DirectoryReader {
    #[cfg(not(target_os = "macos"))]
    Standard(fs::ReadDir),
    #[cfg(target_os = "macos")]
    Portable(bulk::PortableDirectory),
    #[cfg(target_os = "macos")]
    Bulk(bulk::BulkDirectory),
}
impl DirectoryFrame {
    fn open_layer(path: &Path, device: Option<u64>) -> std::io::Result<Self> {
        #[cfg(target_os = "macos")]
        {
            Self::open_on_device(path, false, device)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (path, device);
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Safe directory listing requires the macOS descriptor reader",
            ))
        }
    }
    fn child_metadata(&self, name: &std::ffi::OsStr) -> std::io::Result<InventoryMeta> {
        #[cfg(target_os = "macos")]
        match &self.reader {
            DirectoryReader::Portable(reader) => reader.child_metadata(name),
            DirectoryReader::Bulk(reader) => reader.child_metadata(name),
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = name;
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Relative metadata is unavailable for this reader",
            ))
        }
    }
    #[cfg(all(test, target_os = "macos"))]
    fn node_metadata(&self, child: &InventoryNode) -> std::io::Result<InventoryMeta> {
        if let Some(error) = &child.error {
            return Err(std::io::Error::other(error.clone()));
        }
        if let Some(meta) = &child.metadata {
            return Ok(meta.clone());
        }
        self.child_metadata(child.path.file_name().unwrap_or_default())
    }

    #[cfg(test)]
    fn open(path: &Path, native: bool) -> std::io::Result<Self> {
        Self::open_on_device(path, native, None)
    }
    #[cfg(any(test, target_os = "macos"))]
    fn open_on_device(path: &Path, native: bool, device: Option<u64>) -> std::io::Result<Self> {
        Self::open_with_slot(path, native, device, None)
    }
    fn open_with_slot(
        path: &Path,
        native: bool,
        device: Option<u64>,
        slot: Option<OpenSlot>,
    ) -> std::io::Result<Self> {
        #[cfg(target_os = "macos")]
        {
            let file = bulk::open_directory(path, device)?;
            Self::from_file(path, native, file, slot)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (native, device);
            Ok(Self {
                path: path.to_path_buf(),
                reader: DirectoryReader::Standard(fs::read_dir(path)?),
                compact_id: None,
                dense_mark: Default::default(),
                inventory: None,
                slot,
            })
        }
    }
    fn open_verified(
        path: &Path,
        native: bool,
        expected: &InventoryMeta,
        budget: Option<&Arc<ScanBudget>>,
    ) -> std::io::Result<Self> {
        let slot = budget.map(ScanBudget::reserved_slot);
        #[cfg(target_os = "macos")]
        {
            let file = bulk::open_directory(path, Some(expected.device))?;
            bulk::verify_identity(&file, expected)?;
            Self::from_file(path, native, file, slot)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let actual = InventoryMeta::read(path)?;
            if !actual.directory
                || actual.device != expected.device
                || actual.inode != expected.inode
            {
                return Err(std::io::Error::other(
                    "Directory identity changed before traversal",
                ));
            }
            Self::open_with_slot(path, native, Some(expected.device), slot)
        }
    }
    #[cfg(target_os = "macos")]
    fn from_file(
        path: &Path,
        native: bool,
        file: fs::File,
        slot: Option<OpenSlot>,
    ) -> std::io::Result<Self> {
        let file = if native {
            match bulk::BulkDirectory::from_file(file) {
                Ok(reader) => {
                    return Ok(Self {
                        path: path.to_path_buf(),
                        reader: DirectoryReader::Bulk(reader),
                        compact_id: None,
                        dense_mark: Default::default(),
                        inventory: None,
                        slot,
                    })
                }
                Err((error, file)) if error.kind() == std::io::ErrorKind::Unsupported => file,
                Err((error, _)) => return Err(error),
            }
        } else {
            file
        };
        Ok(Self {
            path: path.to_path_buf(),
            reader: DirectoryReader::Portable(bulk::PortableDirectory::from_file(file)?),
            compact_id: None,
            dense_mark: Default::default(),
            inventory: None,
            slot,
        })
    }
    #[cfg(target_os = "macos")]
    fn raw_fd(&self) -> std::os::fd::RawFd {
        match &self.reader {
            DirectoryReader::Portable(reader) => reader.raw_fd(),
            DirectoryReader::Bulk(reader) => reader.raw_fd(),
        }
    }
    #[cfg(target_os = "macos")]
    fn anchor(&self, slot: Option<OpenSlot>) -> std::io::Result<DescriptorAnchor> {
        use std::os::fd::BorrowedFd;
        // Clone the opened descriptor once per root, never its raw DIR pointer.
        let owned = unsafe { BorrowedFd::borrow_raw(self.raw_fd()) }.try_clone_to_owned()?;
        Ok(DescriptorAnchor(Arc::new(PinnedDirectory {
            file: fs::File::from(owned),
            _slot: slot,
        })))
    }
    fn open_child(
        &self,
        path: &Path,
        native: bool,
        expected: &InventoryMeta,
    ) -> std::io::Result<Self> {
        let slot = self.slot.as_ref().map(|slot| slot.budget().reserved_slot());
        #[cfg(target_os = "macos")]
        {
            Self::from_file(
                path,
                native,
                bulk::open_relative(
                    self.raw_fd(),
                    path.file_name().unwrap_or_default(),
                    expected,
                )?,
                slot,
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::open_with_slot(path, native, Some(expected.device), slot)
        }
    }
    fn open_job(
        job: &ScanJob,
        native: bool,
        budget: Option<&Arc<ScanBudget>>,
    ) -> std::io::Result<Self> {
        let slot = budget.map(ScanBudget::reserved_slot);
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            Self::from_file(
                &job.path,
                native,
                bulk::open_relative(
                    job.parent.0.file.as_raw_fd(),
                    job.path.file_name().unwrap_or_default(),
                    &job.metadata,
                )?,
                slot,
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::open_with_slot(&job.path, native, Some(job.metadata.device), slot)
        }
    }
    #[cfg(all(test, target_os = "macos"))]
    fn next(&mut self) -> Option<std::io::Result<InventoryNode>> {
        match &mut self.reader {
            DirectoryReader::Bulk(reader) => reader.next(&self.path),
            DirectoryReader::Portable(reader) => reader.next(&self.path),
        }
    }
}
impl DirectoryReader {
    fn next_child(&mut self) -> Option<std::io::Result<InventoryChild<'_>>> {
        match self {
            #[cfg(not(target_os = "macos"))]
            DirectoryReader::Standard(children) => children.next().map(|r| {
                r.map(|entry| InventoryChild {
                    name: std::borrow::Cow::Owned(entry.file_name()),
                    metadata: None,
                    error: None,
                })
            }),
            #[cfg(target_os = "macos")]
            DirectoryReader::Portable(reader) => reader.next_name().map(|result| {
                result.map(|name| InventoryChild {
                    name: std::borrow::Cow::Borrowed(name),
                    metadata: None,
                    error: None,
                })
            }),
            #[cfg(target_os = "macos")]
            DirectoryReader::Bulk(reader) => reader.next_child(),
        }
    }
}

/// Darwin's metadata-only directory batches. Buffer fields are 4-byte packed and
/// conditional on returned masks; parse every offset/bound rather than casting structs.
#[cfg(target_os = "macos")]
mod bulk {
    #[cfg(test)]
    use super::InventoryNode;
    use super::{InventoryChild, InventoryMeta, BULK_BUFFER_BYTES};
    use std::{
        ffi::OsStr,
        fs::File,
        io,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
        path::Path,
    };
    // Each failed Darwin call leaves its descriptor/cursor usable. In particular,
    // getattrlistbulk advances its cursor only when it returns a positive count;
    // never replay a successful batch. Bound retries so a signal storm remains a
    // visible partial scan rather than making traversal unresponsive indefinitely.
    const INTERRUPTED_RETRIES: usize = 8;
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Operation {
        OpenDirectory,
        OpenRelative,
        Metadata,
        RelativeStat,
        ListStat,
        FdOpenDirectory,
        ReadDirectory,
        BulkRead,
    }
    fn retry_interrupted<T>(
        _operation: Operation,
        mut call: impl FnMut() -> io::Result<T>,
    ) -> io::Result<T> {
        for attempt in 0..=INTERRUPTED_RETRIES {
            #[cfg(test)]
            let result = faults::take(_operation).map_or_else(&mut call, Err);
            #[cfg(not(test))]
            let result = call();
            match result {
                Err(error)
                    if error.raw_os_error() == Some(libc::EINTR)
                        && attempt < INTERRUPTED_RETRIES => {}
                result => return result,
            }
        }
        unreachable!()
    }
    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        common: u32,
        volume: u32,
        directory: u32,
        file: u32,
        fork: u32,
    }
    unsafe extern "C" {
        fn getattrlistbulk(
            fd: i32,
            attributes: *mut AttrList,
            buffer: *mut std::ffi::c_void,
            size: usize,
            options: u64,
        ) -> i32;
    }
    pub(super) fn open_directory(path: &Path, device: Option<u64>) -> io::Result<File> {
        use std::os::unix::fs::MetadataExt;

        let path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW_ANY. O_NOFOLLOW
        // and O_NOFOLLOW_ANY are mutually exclusive. Use the raw call because
        // std::OpenOptions retries EINTR internally without a bound.
        let fd = retry_interrupted(Operation::OpenDirectory, || {
            let fd = unsafe { libc::open(path.as_ptr(), 0x00100000 | 0x01000000 | 0x20000000) };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(fd)
            }
        })?;
        let file = unsafe { File::from_raw_fd(fd) };
        let metadata = retry_interrupted(Operation::Metadata, || file.metadata())?;
        if super::placeholder(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Cloud placeholder directory is excluded",
            ));
        }
        if device.is_some_and(|device| metadata.dev() != device) {
            return Err(io::Error::other("Directory is on a different filesystem"));
        }
        Ok(file)
    }
    unsafe extern "C" {
        #[cfg_attr(target_arch = "x86_64", link_name = "fdopendir$INODE64")]
        fn fdopendir(fd: i32) -> *mut std::ffi::c_void;
        #[cfg_attr(target_arch = "x86_64", link_name = "readdir$INODE64")]
        fn readdir(directory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn closedir(directory: *mut std::ffi::c_void) -> i32;
        fn dirfd(directory: *mut std::ffi::c_void) -> i32;
        fn openat(fd: i32, path: *const std::ffi::c_char, flags: i32, ...) -> i32;
        fn __error() -> *mut i32;
    }
    pub(super) fn open_relative(
        fd: i32,
        name: &OsStr,
        expected: &InventoryMeta,
    ) -> io::Result<File> {
        use std::os::fd::FromRawFd;
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
            return Err(invalid());
        }
        let name = std::ffi::CString::new(bytes).map_err(|_| invalid())?;
        // O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC: the parent descriptor is trusted.
        let fd = retry_interrupted(Operation::OpenRelative, || {
            let child = unsafe { openat(fd, name.as_ptr(), 0x00000100 | 0x00100000 | 0x01000000) };
            if child < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(child)
            }
        })?;
        let file = unsafe { File::from_raw_fd(fd) };
        verify_identity(&file, expected)?;
        Ok(file)
    }
    pub(super) fn verify_identity(file: &File, expected: &InventoryMeta) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let actual = retry_interrupted(Operation::Metadata, || file.metadata())?;
        if !actual.is_dir() || actual.dev() != expected.device || actual.ino() != expected.inode {
            return Err(io::Error::other(
                "Directory identity changed before traversal",
            ));
        }
        if super::placeholder(&actual) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Cloud placeholder directory is excluded",
            ));
        }
        Ok(())
    }
    pub(super) fn metadata_at(fd: i32, name: &OsStr) -> io::Result<InventoryMeta> {
        stat_at(fd, name, Operation::RelativeStat)
    }

    pub(super) fn stat_relative(fd: i32, name: &OsStr) -> io::Result<InventoryMeta> {
        stat_at(fd, name, Operation::ListStat)
    }

    fn stat_at(fd: i32, name: &OsStr, operation: Operation) -> io::Result<InventoryMeta> {
        let name = name.as_bytes();
        if name.is_empty()
            || name == b"."
            || name == b".."
            || name.contains(&b'/')
            || name.contains(&0)
        {
            return Err(invalid());
        }
        let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 1025];
        let fallback;
        let name = if name.len() < buffer.len() {
            let ptr = buffer.as_mut_ptr().cast::<u8>();
            // Only the component and its terminating NUL are handed to the
            // kernel. The rest of the stack buffer remains uninitialized.
            unsafe {
                std::ptr::copy_nonoverlapping(name.as_ptr(), ptr, name.len());
                ptr.add(name.len()).write(0);
            }
            ptr.cast()
        } else {
            fallback = std::ffi::CString::new(name).map_err(|_| invalid())?;
            fallback.as_ptr()
        };
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        retry_interrupted(operation, || {
            // `fd` anchors the admitted parent. Observe the named inode
            // without opening it or following a final symlink.
            if unsafe { libc::fstatat(fd, name, stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) } == 0
            {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        })?;
        let stat = unsafe { stat.assume_init() };
        Ok(inventory_from_stat(&stat))
    }

    fn inventory_from_stat(stat: &libc::stat) -> InventoryMeta {
        let kind = stat.st_mode & libc::S_IFMT;
        let directory = kind == libc::S_IFDIR;
        InventoryMeta {
            directory,
            symlink: kind == libc::S_IFLNK,
            allocated: (stat.st_blocks as u64).saturating_mul(512),
            logical: if directory { 0 } else { stat.st_size as u64 },
            device: stat.st_dev as u64,
            inode: stat.st_ino,
            links: u64::from(stat.st_nlink),
            dataless: stat.st_flags & 0x40000000 != 0,
            mount: false,
        }
    }
    // Descriptor-backed fallback for filesystems without getattrlistbulk support.
    // Never reopen through read_dir(path), which would undo O_NOFOLLOW rejection.
    pub(super) struct PortableDirectory {
        directory: *mut std::ffi::c_void,
        ended: bool,
    }
    impl PortableDirectory {
        pub fn from_file(file: File) -> io::Result<Self> {
            use std::os::fd::{FromRawFd, IntoRawFd};
            let fd = file.into_raw_fd();
            let directory = match retry_interrupted(Operation::FdOpenDirectory, || {
                let directory = unsafe { fdopendir(fd) };
                if directory.is_null() {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(directory)
                }
            }) {
                Ok(directory) => directory,
                Err(error) => {
                    drop(unsafe { File::from_raw_fd(fd) });
                    return Err(error);
                }
            };
            Ok(Self {
                directory,
                ended: false,
            })
        }
        pub fn raw_fd(&self) -> std::os::fd::RawFd {
            unsafe { dirfd(self.directory) }
        }
        /// Metadata stays relative to the directory we actually opened, even
        /// if an ancestor is replaced after enumeration. fstatat neither
        /// follows the final symlink nor needs another descriptor.
        pub fn child_metadata(&self, name: &OsStr) -> io::Result<InventoryMeta> {
            metadata_at(unsafe { dirfd(self.directory) }, name)
        }
        #[cfg(test)]
        pub fn next(&mut self, parent: &Path) -> Option<io::Result<InventoryNode>> {
            self.next_name().map(|result| {
                result.map(|name| InventoryNode {
                    path: parent.join(name),
                    metadata: None,
                    error: None,
                })
            })
        }
        pub fn next_name(&mut self) -> Option<io::Result<&OsStr>> {
            if self.ended {
                return None;
            }
            loop {
                let entry = match retry_interrupted(Operation::ReadDirectory, || {
                    unsafe {
                        *__error() = 0;
                    }
                    let entry = unsafe { readdir(self.directory) }.cast::<u8>();
                    if !entry.is_null() {
                        Ok(Some(entry))
                    } else {
                        let error = io::Error::last_os_error();
                        if error.raw_os_error() == Some(0) {
                            Ok(None)
                        } else {
                            Err(error)
                        }
                    }
                }) {
                    Ok(Some(entry)) => entry,
                    Ok(None) => {
                        self.ended = true;
                        return None;
                    }
                    Err(error) => {
                        self.ended = true;
                        return Some(Err(error));
                    }
                };
                // Darwin struct dirent: ino64, seekoff64, reclen16, namlen16, type8, name[].
                let reclen =
                    unsafe { std::ptr::read_unaligned(entry.add(16).cast::<u16>()) } as usize;
                let namlen =
                    unsafe { std::ptr::read_unaligned(entry.add(18).cast::<u16>()) } as usize;
                if namlen == 0 || namlen > 1024 || 21 + namlen >= reclen {
                    return Some(Err(invalid()));
                }
                let name = unsafe { std::slice::from_raw_parts(entry.add(21), namlen) };
                if name == b"." || name == b".." {
                    continue;
                }
                if name.contains(&b'/') || name.contains(&0) {
                    return Some(Err(invalid()));
                }
                return Some(Ok(OsStr::from_bytes(name)));
            }
        }
    }
    impl Drop for PortableDirectory {
        fn drop(&mut self) {
            unsafe {
                closedir(self.directory);
            }
        }
    }
    const COMMON: u32 = 0x80000000 | 0x20000000 | 0x02000000 | 0x00040000 | 0x8 | 0x2 | 0x1;
    const DIR: u32 = 0x4 | 0x8;
    const FILE: u32 = 0x1 | 0x4 | 0x200;
    thread_local! {
        static BUFFERS: std::cell::RefCell<Vec<Vec<u64>>> = const {
            std::cell::RefCell::new(Vec::new())
        };
    }
    struct BulkBuffer(Vec<u64>);
    impl BulkBuffer {
        fn checkout() -> Self {
            Self(BUFFERS.with(|pool| {
                pool.borrow_mut()
                    .pop()
                    .unwrap_or_else(|| vec![0; BULK_BUFFER_BYTES / 8])
            }))
        }
    }
    impl Drop for BulkBuffer {
        fn drop(&mut self) {
            if self.0.len() == BULK_BUFFER_BYTES / 8 {
                let _ = BUFFERS.try_with(|pool| {
                    let mut pool = pool.borrow_mut();
                    if pool.len() < super::MAX_DIRECTORY_HANDLES {
                        pool.push(std::mem::take(&mut self.0));
                    }
                });
            }
        }
    }
    pub(super) struct BulkDirectory {
        file: File,
        buffer: BulkBuffer,
        offset: usize,
        remaining: usize,
        ended: bool,
    }
    impl BulkDirectory {
        pub fn child_metadata(&self, name: &OsStr) -> io::Result<InventoryMeta> {
            metadata_at(self.file.as_raw_fd(), name)
        }
        #[cfg(test)]
        pub fn open(path: &Path, device: Option<u64>) -> io::Result<Self> {
            Self::from_file(open_directory(path, device)?).map_err(|(error, _)| error)
        }
        pub fn raw_fd(&self) -> std::os::fd::RawFd {
            self.file.as_raw_fd()
        }
        pub fn from_file(file: File) -> Result<Self, (io::Error, File)> {
            let mut this = Self {
                file,
                buffer: BulkBuffer::checkout(),
                offset: 0,
                remaining: 0,
                ended: false,
            };
            if let Err(error) = this.fill() {
                let error = if matches!(error.raw_os_error(), Some(22 | 45 | 78)) {
                    io::Error::new(io::ErrorKind::Unsupported, error)
                } else {
                    error
                };
                return Err((error, this.file));
            }
            Ok(this)
        }
        fn bytes(&self) -> &[u8] {
            unsafe {
                std::slice::from_raw_parts(
                    self.buffer.0.as_ptr().cast::<u8>(),
                    self.buffer.0.len() * 8,
                )
            }
        }
        fn fill(&mut self) -> io::Result<()> {
            let count = retry_interrupted(Operation::BulkRead, || {
                let mut attributes = AttrList {
                    bitmapcount: 5,
                    reserved: 0,
                    common: COMMON,
                    volume: 0,
                    directory: DIR,
                    file: FILE,
                    fork: 0,
                };
                let count = unsafe {
                    getattrlistbulk(
                        self.file.as_raw_fd(),
                        &mut attributes,
                        self.buffer.0.as_mut_ptr().cast(),
                        self.buffer.0.len() * 8,
                        0,
                    )
                };
                if count < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(count)
                }
            })?;
            self.offset = 0;
            self.remaining = count as usize;
            self.ended = count == 0;
            Ok(())
        }
        #[cfg(test)]
        pub fn next(&mut self, parent: &Path) -> Option<io::Result<InventoryNode>> {
            self.next_child()
                .map(|result| result.map(|child| child.owned(parent)))
        }
        pub fn next_child(&mut self) -> Option<io::Result<InventoryChild<'_>>> {
            if self.remaining == 0 {
                if self.ended {
                    return None;
                }
                if let Err(e) = self.fill() {
                    self.ended = true;
                    return Some(Err(e));
                }
                if self.ended {
                    return None;
                }
            }
            let available = &self.bytes()[self.offset..];
            let length = read_u32(available, 0).unwrap_or(0) as usize;
            if length < 24 || length > available.len() {
                self.ended = true;
                self.remaining = 0;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid Darwin directory batch record",
                )));
            }
            let offset = self.offset;
            self.offset += length;
            self.remaining -= 1;
            let result = parse_child(&self.bytes()[offset..offset + length], |name| {
                metadata_at(self.file.as_raw_fd(), name)
            });
            Some(result)
        }
    }
    fn read_u32(b: &[u8], offset: usize) -> Option<u32> {
        Some(u32::from_ne_bytes(
            b.get(offset..offset + 4)?.try_into().ok()?,
        ))
    }
    fn read_u64(b: &[u8], offset: usize) -> Option<u64> {
        Some(u64::from_ne_bytes(
            b.get(offset..offset + 8)?.try_into().ok()?,
        ))
    }
    fn take32(b: &[u8], offset: &mut usize, present: bool) -> Option<u32> {
        if !present {
            return None;
        }
        let value = read_u32(b, *offset);
        *offset += 4;
        value
    }
    fn take64(b: &[u8], offset: &mut usize, present: bool) -> Option<u64> {
        if !present {
            return None;
        }
        let value = read_u64(b, *offset);
        *offset += 8;
        value
    }
    fn invalid() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid Darwin directory batch attributes",
        )
    }
    #[cfg(test)]
    fn parse(record: &[u8], parent: &Path) -> io::Result<InventoryNode> {
        parse_child(record, |_| Err(io::Error::from_raw_os_error(libc::EINTR)))
            .map(|child| child.owned(parent))
    }
    fn parse_child(
        record: &[u8],
        recover: impl FnOnce(&OsStr) -> io::Result<InventoryMeta>,
    ) -> io::Result<InventoryChild<'_>> {
        let common = read_u32(record, 4).ok_or_else(invalid)?;
        let directory = read_u32(record, 12).ok_or_else(invalid)?;
        let file = read_u32(record, 16).ok_or_else(invalid)?;
        let mut cursor = 24;
        let error = take32(record, &mut cursor, common & 0x20000000 != 0).unwrap_or(0);
        if common & 1 == 0 {
            return Err(invalid());
        }
        let name_reference = cursor;
        let displacement = read_u32(record, cursor).ok_or_else(invalid)? as i32 as i64;
        let name_length = read_u32(record, cursor + 4).ok_or_else(invalid)? as usize;
        cursor += 8;
        let name_start = (name_reference as i64)
            .checked_add(displacement)
            .filter(|p| *p >= 0)
            .ok_or_else(invalid)? as usize;
        let name = record
            .get(name_start..name_start.checked_add(name_length).ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        let name = name.strip_suffix(&[0]).ok_or_else(invalid)?;
        if name.is_empty()
            || name == b"."
            || name == b".."
            || name.contains(&b'/')
            || name.contains(&0)
        {
            return Err(invalid());
        }
        let name = std::borrow::Cow::Borrowed(OsStr::from_bytes(name));
        if error != 0 {
            if error as i32 == libc::EINTR {
                return Ok(match recover(&name) {
                    Ok(metadata) => InventoryChild {
                        name,
                        metadata: Some(metadata),
                        error: None,
                    },
                    Err(error) => InventoryChild {
                        name,
                        metadata: None,
                        error: Some(error),
                    },
                });
            }
            return Ok(InventoryChild {
                name,
                metadata: None,
                error: Some(io::Error::from_raw_os_error(error as i32)),
            });
        }
        let device = take32(record, &mut cursor, common & 2 != 0).map(|v| v as u64);
        let kind = take32(record, &mut cursor, common & 8 != 0);
        let flags = take32(record, &mut cursor, common & 0x40000 != 0);
        let inode = take64(record, &mut cursor, common & 0x02000000 != 0);
        let mount = take32(record, &mut cursor, directory & 4 != 0);
        let dir_allocated = take64(record, &mut cursor, directory & 8 != 0);
        let links = take32(record, &mut cursor, file & 1 != 0).map(|v| v as u64);
        let file_allocated = take64(record, &mut cursor, file & 4 != 0);
        let logical = take64(record, &mut cursor, file & 0x200 != 0);
        let metadata = (|| {
            let kind = kind?;
            let directory = kind == 2;
            Some(InventoryMeta {
                directory,
                symlink: kind == 5,
                allocated: if directory {
                    dir_allocated?
                } else {
                    file_allocated?
                },
                logical: if directory { 0 } else { logical? },
                device: device?,
                inode: inode?,
                links: if directory { 1 } else { links? },
                dataless: flags? & 0x40000000 != 0,
                mount: directory && mount? & 3 != 0,
            })
        })();
        Ok(InventoryChild {
            name,
            metadata,
            error: None,
        })
    }
    #[cfg(test)]
    mod faults {
        use super::Operation;
        use std::{cell::RefCell, collections::VecDeque, io};

        #[derive(Default)]
        struct State {
            pending: VecDeque<(Operation, i32)>,
            calls: Vec<Operation>,
        }
        thread_local! { static STATE: RefCell<Option<State>> = const { RefCell::new(None) }; }
        pub(super) struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                STATE.with(|state| *state.borrow_mut() = None);
            }
        }
        pub(super) fn inject(errors: impl IntoIterator<Item = (Operation, i32)>) -> Guard {
            STATE.with(|state| {
                *state.borrow_mut() = Some(State {
                    pending: errors.into_iter().collect(),
                    calls: Vec::new(),
                });
            });
            Guard
        }
        pub(super) fn take(operation: Operation) -> Option<io::Error> {
            STATE.with(|state| {
                let mut slot = state.borrow_mut();
                let state = slot.as_mut()?;
                state.calls.push(operation);
                if state
                    .pending
                    .front()
                    .is_some_and(|(next, _)| *next == operation)
                {
                    state
                        .pending
                        .pop_front()
                        .map(|(_, error)| io::Error::from_raw_os_error(error))
                } else {
                    None
                }
            })
        }
        pub(super) fn calls(operation: Operation) -> usize {
            STATE.with(|state| {
                state.borrow().as_ref().map_or(0, |state| {
                    state
                        .calls
                        .iter()
                        .filter(|&&call| call == operation)
                        .count()
                })
            })
        }
    }
    #[cfg(test)]
    mod retry_tests {
        use super::*;
        use std::{
            collections::BTreeSet,
            fs,
            path::PathBuf,
            sync::atomic::{AtomicUsize, Ordering},
        };

        struct Fixture(PathBuf);
        impl Fixture {
            fn new() -> Self {
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let root = std::env::temp_dir().join(format!(
                    "cublet-eintr-{}-{nonce}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                fs::create_dir(&root).unwrap();
                // macOS temp_dir commonly starts at /var, an ancestor symlink
                // which the production O_NOFOLLOW_ANY guard correctly rejects.
                Self(fs::canonicalize(root).unwrap())
            }
            fn reader(&self) -> BulkDirectory {
                // Force several native batches, independently of the production
                // buffer size, to exercise failures after an earlier success.
                BulkDirectory {
                    file: open_directory(&self.0, None).unwrap(),
                    buffer: BulkBuffer(vec![0; 64]),
                    offset: 0,
                    remaining: 0,
                    ended: false,
                }
            }
        }
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fn error_record(name: &[u8], error: i32) -> Vec<u8> {
            let length = (36 + name.len() + 1 + 7) & !7;
            let mut record = vec![0; length];
            record[0..4].copy_from_slice(&(length as u32).to_ne_bytes());
            record[4..8].copy_from_slice(&0xa0000001u32.to_ne_bytes());
            record[24..28].copy_from_slice(&error.to_ne_bytes());
            record[28..32].copy_from_slice(&8u32.to_ne_bytes());
            record[32..36].copy_from_slice(&((name.len() + 1) as u32).to_ne_bytes());
            record[36..36 + name.len()].copy_from_slice(name);
            record
        }
        fn set_record(reader: &mut BulkDirectory, record: &[u8]) {
            reader.buffer = BulkBuffer(
                record
                    .chunks_exact(8)
                    .map(|bytes| u64::from_ne_bytes(bytes.try_into().unwrap()))
                    .collect(),
            );
            reader.offset = 0;
            reader.remaining = 1;
        }
        fn names(reader: &mut BulkDirectory, parent: &Path) -> Vec<PathBuf> {
            let mut found = Vec::new();
            while let Some(node) = reader.next(parent) {
                found.push(node.unwrap().path);
            }
            found
        }
        #[test]
        fn live_page_stats_only_returned_names_and_retries_eintr() {
            let fixture = Fixture::new();
            let path = fixture.0.join("page-fixture");
            fs::create_dir(&path).unwrap();
            for i in 0..64 {
                fs::write(path.join(format!("row-{i:03}")), [i as u8; 31]).unwrap();
            }
            let run = super::super::tests::fixture_run(&path);
            let _fault = faults::inject([(Operation::ListStat, libc::EINTR)]);
            let after = super::super::string(&path.join("row-030"));
            let page =
                super::super::directory_page(&run, &super::super::string(&path), Some(&after), 3)
                    .unwrap();
            assert_eq!(
                page.entries
                    .iter()
                    .map(|item| item.name.as_str())
                    .collect::<Vec<_>>(),
                ["row-031", "row-032", "row-033"]
            );
            assert!(page
                .entries
                .iter()
                .all(|item| item.logical_bytes == Some(31)));
            assert_eq!(
                page.next_after_path,
                Some(super::super::string(&path.join("row-033")))
            );
            assert!(page.has_more && page.issues.is_empty());
            assert_eq!(faults::calls(Operation::ListStat), 4);
            assert_eq!(faults::calls(Operation::RelativeStat), 0);
            assert_eq!(faults::calls(Operation::BulkRead), 0);
        }

        #[test]
        fn relative_stat_preserves_allocated_metadata_and_lexical_exclusions_precede_it() {
            let fixture = Fixture::new();
            let path = fixture.0.join("Library");
            fs::create_dir_all(path.join("CloudStorage")).unwrap();
            fs::write(path.join("actual"), [3; 32]).unwrap();
            fs::hard_link(path.join("actual"), path.join("hardlink")).unwrap();
            std::os::unix::fs::symlink(path.join("actual"), path.join("link")).unwrap();
            let fd = open_directory(&path, None).unwrap();
            for name in ["CloudStorage", "actual", "hardlink", "link"] {
                let name = OsStr::new(name);
                assert_eq!(
                    stat_relative(fd.as_raw_fd(), name).unwrap(),
                    event_open_metadata(fd.as_raw_fd(), name).unwrap(),
                );
            }
            let run = super::super::tests::fixture_run(&path);
            let _fault = faults::inject([]);
            let page =
                super::super::directory_page(&run, &super::super::string(&path), None, 10).unwrap();
            assert_eq!(page.entries[0].name, "CloudStorage");
            assert_eq!(page.entries[0].measurement, "excluded");
            assert_eq!(
                page.entries[1].hard_link_identity,
                page.entries[2].hard_link_identity
            );
            assert!(page.entries[1].hard_link_identity.is_some());
            assert_eq!(page.entries[3].kind, "symlink");
            assert_eq!(faults::calls(Operation::ListStat), 3);
        }

        // Independent oracle for the retired openat + fstat path. Never used
        // by the portable scanner or the live listing.
        fn event_open_metadata(fd: i32, name: &OsStr) -> io::Result<InventoryMeta> {
            let name = std::ffi::CString::new(name.as_bytes())?;
            let child = unsafe {
                openat(
                    fd,
                    name.as_ptr(),
                    libc::O_EVTONLY | libc::O_SYMLINK | libc::O_CLOEXEC,
                )
            };
            if child < 0 {
                return Err(io::Error::last_os_error());
            }
            let file = unsafe { File::from_raw_fd(child) };
            Ok(InventoryMeta::from_metadata(&file.metadata()?))
        }

        #[test]
        fn one_stat_matches_event_open_and_bulk_with_nofollow_and_dataless() {
            use std::os::unix::fs::symlink;

            let fixture = Fixture::new();
            let root = &fixture.0;
            fs::create_dir_all(root.join("dir/nested")).unwrap();
            fs::write(root.join("file"), [0x42; 8192]).unwrap();
            fs::hard_link(root.join("file"), root.join("alias")).unwrap();
            symlink("dir", root.join("dir-symlink")).unwrap();
            symlink("does-not-exist", root.join("dangling")).unwrap();

            let directory = open_directory(root, None).unwrap();
            let fd = directory.as_raw_fd();
            let mut bulk = BulkDirectory::open(root, None).unwrap();
            let mut measured = 0;
            while let Some(node) = bulk.next(root) {
                let node = node.unwrap();
                let name = node.path.file_name().unwrap();
                let stat = metadata_at(fd, name).unwrap();
                assert_eq!(stat, event_open_metadata(fd, name).unwrap(), "{name:?}");
                let mut native = node
                    .metadata
                    .unwrap_or_else(|| bulk.child_metadata(name).unwrap());
                if native.directory {
                    // The bulk API does not request directory link counts.
                    native.links = stat.links;
                }
                assert_eq!(stat, native, "{name:?}");
                measured += 1;
            }
            assert_eq!(measured, 5);
            assert!(metadata_at(fd, OsStr::new("dangling")).unwrap().symlink);

            // SF_DATALESS cannot be set on an owned test file. Test conversion
            // using a real struct stat with only this flag changed in memory.
            let mut raw = std::mem::MaybeUninit::<libc::stat>::uninit();
            assert_eq!(unsafe { libc::fstat(fd, raw.as_mut_ptr()) }, 0);
            let mut raw = unsafe { raw.assume_init() };
            raw.st_flags = 0x4000_0000;
            assert!(inventory_from_stat(&raw).dataless);
            raw.st_flags = 0x2000_0000;
            assert!(!inventory_from_stat(&raw).dataless);
        }

        #[test]
        fn relative_stat_rejects_non_components_and_surfaces_eacces() {
            let fixture = Fixture::new();
            let directory = open_directory(&fixture.0, None).unwrap();
            let _fault = faults::inject([(Operation::RelativeStat, libc::EACCES)]);
            let fd = directory.as_raw_fd();
            for name in ["", ".", "..", "a/b", "a\0b"] {
                assert_eq!(
                    metadata_at(fd, OsStr::new(name)).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            assert_eq!(faults::calls(Operation::RelativeStat), 0);
            assert_eq!(
                metadata_at(fd, OsStr::new("child"))
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EACCES)
            );
            assert_eq!(faults::calls(Operation::RelativeStat), 1);
            assert_eq!(faults::calls(Operation::Metadata), 0);
        }

        #[test]
        fn basic_walk_only_stats_admitted_entries() {
            use super::super::{home, scan_job, tests::fixture_run, HardlinkOwners};
            use std::sync::{Arc, Mutex};

            let nonce = Fixture::new();
            let fixture = Fixture(home().unwrap().join(nonce.0.file_name().unwrap()));
            let root = &fixture.0;
            let protected = root.join("Family.photoslibrary");
            fs::create_dir_all(&protected).unwrap();
            fs::write(protected.join("not-measured"), b"private").unwrap();
            fs::write(root.join("public"), b"public").unwrap();
            let mut run = fixture_run(root);
            Arc::get_mut(&mut run).unwrap().allow_protected = false;
            let _fault = faults::inject([]);
            scan_job(&run, root, root, &Mutex::new(HardlinkOwners::new()), true);
            let snapshot = run.snapshot.lock().unwrap();
            assert_eq!(snapshot.scanned_files, 1);
            assert!(snapshot.issues.iter().any(|issue| {
                issue.kind == "permission-excluded" && Path::new(&issue.path) == protected
            }));
            assert_eq!(faults::calls(Operation::BulkRead), 0);
            assert_eq!(
                faults::calls(Operation::RelativeStat),
                3,
                "root device, root identity, and public file only"
            );
        }
        #[test]
        fn bulk_batch_recycles_the_same_initialized_storage() {
            let mut buffer = BulkBuffer::checkout();
            let pointer = buffer.0.as_ptr();
            buffer.0[0] = 0x0123_4567_89ab_cdef;
            drop(buffer);
            let reused = BulkBuffer::checkout();
            assert_eq!(reused.0.as_ptr(), pointer);
            assert_eq!(reused.0[0], 0x0123_4567_89ab_cdef);
        }
        #[test]
        fn bulk_cursor_retries_initial_and_later_batches_without_replay() {
            let fixture = Fixture::new();
            let expected: BTreeSet<_> = (0..24)
                .map(|n| {
                    let path = fixture.0.join(format!("entry-{n:02}"));
                    fs::write(&path, b"data").unwrap();
                    path
                })
                .collect();
            let mut reader = fixture.reader();
            let mut found = Vec::new();
            {
                let _fault = faults::inject([(Operation::BulkRead, libc::EINTR)]);
                found.push(reader.next(&fixture.0).unwrap().unwrap().path);
                assert_eq!(faults::calls(Operation::BulkRead), 2);
                while reader.remaining > 0 {
                    found.push(reader.next(&fixture.0).unwrap().unwrap().path);
                }
            }
            assert!(
                found.len() < expected.len(),
                "fixture must span native batches"
            );
            {
                let _fault = faults::inject([(Operation::BulkRead, libc::EINTR)]);
                found.extend(names(&mut reader, &fixture.0));
                assert!(faults::calls(Operation::BulkRead) >= 3);
            }
            assert_eq!(
                found.len(),
                expected.len(),
                "successful batches must not be replayed"
            );
            assert_eq!(found.into_iter().collect::<BTreeSet<_>>(), expected);
        }
        #[test]
        fn bulk_retry_exhaustion_and_real_errors_remain_terminal() {
            let fixture = Fixture::new();
            for error in [libc::EINTR, libc::EACCES, libc::EIO] {
                let mut reader = fixture.reader();
                let attempts = if error == libc::EINTR {
                    INTERRUPTED_RETRIES + 1
                } else {
                    1
                };
                let _fault =
                    faults::inject(std::iter::repeat_n((Operation::BulkRead, error), attempts));
                assert_eq!(
                    reader
                        .next(&fixture.0)
                        .unwrap()
                        .err()
                        .unwrap()
                        .raw_os_error(),
                    Some(error)
                );
                assert!(reader.next(&fixture.0).is_none());
                assert_eq!(faults::calls(Operation::BulkRead), attempts);
            }
        }
        #[test]
        fn portable_cursor_recovers_eintr_and_distinguishes_eof_from_errors() {
            let fixture = Fixture::new();
            for name in ["a", "b"] {
                fs::write(fixture.0.join(name), name).unwrap();
            }
            let _fault = faults::inject([
                (Operation::FdOpenDirectory, libc::EINTR),
                (Operation::ReadDirectory, libc::EINTR),
            ]);
            let mut reader =
                PortableDirectory::from_file(open_directory(&fixture.0, None).unwrap()).unwrap();
            let mut found = BTreeSet::new();
            while let Some(node) = reader.next(&fixture.0) {
                assert!(found.insert(node.unwrap().path));
            }
            assert_eq!(
                found,
                BTreeSet::from([fixture.0.join("a"), fixture.0.join("b")])
            );
            assert!(reader.next(&fixture.0).is_none());
            assert_eq!(faults::calls(Operation::FdOpenDirectory), 2);
            drop(_fault);
            for error in [libc::EINTR, libc::EACCES] {
                let mut reader =
                    PortableDirectory::from_file(open_directory(&fixture.0, None).unwrap())
                        .unwrap();
                let attempts = if error == libc::EINTR {
                    INTERRUPTED_RETRIES + 1
                } else {
                    1
                };
                let _fault = faults::inject(std::iter::repeat_n(
                    (Operation::ReadDirectory, error),
                    attempts,
                ));
                assert_eq!(
                    reader
                        .next(&fixture.0)
                        .unwrap()
                        .err()
                        .unwrap()
                        .raw_os_error(),
                    Some(error)
                );
                assert!(reader.next(&fixture.0).is_none());
                assert_eq!(faults::calls(Operation::ReadDirectory), attempts);
            }
        }
        #[test]
        fn descriptor_open_and_stat_retry_without_weakening_nofollow_or_identity() {
            use std::os::unix::fs::symlink;
            let fixture = Fixture::new();
            let child = fixture.0.join("child");
            fs::create_dir(&child).unwrap();
            symlink(&child, fixture.0.join("link")).unwrap();
            let expected = InventoryMeta::from_metadata(&fs::symlink_metadata(&child).unwrap());
            let _fault = faults::inject([
                (Operation::OpenDirectory, libc::EINTR),
                (Operation::Metadata, libc::EINTR),
                (Operation::OpenRelative, libc::EINTR),
                (Operation::Metadata, libc::EINTR),
                (Operation::RelativeStat, libc::EINTR),
            ]);
            let parent = open_directory(&fixture.0, Some(expected.device)).unwrap();
            let opened = open_relative(parent.as_raw_fd(), OsStr::new("child"), &expected).unwrap();
            assert!(opened.metadata().unwrap().is_dir());
            let actual = metadata_at(parent.as_raw_fd(), OsStr::new("child")).unwrap();
            assert_eq!(actual.inode, expected.inode);
            assert_eq!(faults::calls(Operation::OpenDirectory), 2);
            assert_eq!(faults::calls(Operation::OpenRelative), 2);
            assert_eq!(faults::calls(Operation::RelativeStat), 2);
            assert_eq!(faults::calls(Operation::Metadata), 4);
            assert!(open_relative(parent.as_raw_fd(), OsStr::new("link"), &expected).is_err());
            assert!(open_directory(&fixture.0.join("link"), None).is_err());
            assert!(
                metadata_at(parent.as_raw_fd(), OsStr::new("link"))
                    .unwrap()
                    .symlink
            );
            let mut wrong_device = expected.clone();
            wrong_device.device ^= 1;
            assert!(open_relative(parent.as_raw_fd(), OsStr::new("child"), &wrong_device).is_err());
            assert!(open_directory(&fixture.0, Some(wrong_device.device)).is_err());
        }
        #[test]
        fn per_entry_eintr_recovers_metadata_from_original_parent_after_rename() {
            let fixture = Fixture::new();
            let original = fixture.0.join("original");
            fs::create_dir(&original).unwrap();
            fs::write(original.join("child"), b"original").unwrap();
            let expected = fs::symlink_metadata(original.join("child")).unwrap();
            let mut reader = BulkDirectory {
                file: open_directory(&original, None).unwrap(),
                buffer: BulkBuffer(Vec::new()),
                offset: 0,
                remaining: 0,
                ended: false,
            };
            fs::rename(&original, fixture.0.join("renamed")).unwrap();
            fs::create_dir(&original).unwrap();
            fs::write(
                original.join("child"),
                b"replacement has different metadata",
            )
            .unwrap();
            set_record(&mut reader, &error_record(b"child", libc::EINTR));
            let _fault = faults::inject([(Operation::RelativeStat, libc::EINTR)]);
            let node = reader.next(&original).unwrap().unwrap();
            let metadata = node.metadata.unwrap();
            assert!(node.error.is_none());
            assert_eq!(
                metadata.inode,
                InventoryMeta::from_metadata(&expected).inode
            );
            assert_eq!(metadata.logical, expected.len());
            assert_eq!(
                reader.remaining, 0,
                "the error record is consumed exactly once"
            );
            assert_eq!(faults::calls(Operation::RelativeStat), 2);
            assert_eq!(faults::calls(Operation::Metadata), 0);
        }
        #[test]
        fn per_entry_recovery_keeps_real_failures_and_sustained_eintr_visible() {
            let fixture = Fixture::new();
            let mut reader = fixture.reader();
            for error in [libc::EACCES, libc::EIO] {
                set_record(&mut reader, &error_record(b"missing", error));
                let _fault = faults::inject([]);
                let node = reader.next(&fixture.0).unwrap().unwrap();
                assert!(node.metadata.is_none());
                assert_eq!(
                    node.error.unwrap(),
                    io::Error::from_raw_os_error(error).to_string()
                );
                assert_eq!(
                    faults::calls(Operation::RelativeStat),
                    0,
                    "real entry errors are not retried"
                );
            }
            fs::write(fixture.0.join("child"), b"data").unwrap();
            set_record(&mut reader, &error_record(b"child", libc::EINTR));
            let _fault = faults::inject(std::iter::repeat_n(
                (Operation::RelativeStat, libc::EINTR),
                INTERRUPTED_RETRIES + 1,
            ));
            let node = reader.next(&fixture.0).unwrap().unwrap();
            assert!(node.metadata.is_none());
            assert_eq!(
                node.error.unwrap(),
                io::Error::from_raw_os_error(libc::EINTR).to_string()
            );
            assert_eq!(
                faults::calls(Operation::RelativeStat),
                INTERRUPTED_RETRIES + 1
            );
            drop(_fault);
            set_record(&mut reader, &error_record(b"missing", libc::EINTR));
            let node = reader.next(&fixture.0).unwrap().unwrap();
            assert!(node.metadata.is_none());
            assert_eq!(
                node.error.unwrap(),
                io::Error::from_raw_os_error(libc::ENOENT).to_string()
            );
        }
    }
    #[cfg(test)]
    mod parser_tests {
        use super::*;
        fn name_only() -> Vec<u8> {
            let mut record = vec![0u8; 40];
            record[0..4].copy_from_slice(&40u32.to_ne_bytes());
            record[4..8].copy_from_slice(&0x80000001u32.to_ne_bytes());
            record[24..28].copy_from_slice(&8u32.to_ne_bytes());
            record[28..32].copy_from_slice(&2u32.to_ne_bytes());
            record[32] = b'x';
            record
        }
        #[test]
        fn missing_attribute_groups_request_per_entry_stat_fallback() {
            let node = parse(&name_only(), Path::new("/fixture")).unwrap();
            assert_eq!(node.path, Path::new("/fixture/x"));
            assert!(node.metadata.is_none());
        }
        #[test]
        fn malformed_and_truncated_name_references_fail_without_panicking() {
            let record = name_only();
            for length in 0..34 {
                assert!(parse(&record[..length], Path::new("/fixture")).is_err());
            }
            let mut negative = record.clone();
            negative[24..28].copy_from_slice(&i32::MIN.to_ne_bytes());
            assert!(parse(&negative, Path::new("/fixture")).is_err());
            let mut oversized = record;
            oversized[28..32].copy_from_slice(&u32::MAX.to_ne_bytes());
            assert!(parse(&oversized, Path::new("/fixture")).is_err());
        }
    }
}

fn primary_application(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "app")
        && !path
            .ancestors()
            .skip(1)
            .any(|parent| parent.extension().is_some_and(|e| e == "app"))
}
fn installed_application(path: &Path, user_applications: Option<&Path>) -> bool {
    let path = path.strip_prefix("/System/Volumes/Data").unwrap_or(path);
    let installed_under = |root: &Path| path != root && path.starts_with(root);
    installed_under(Path::new("/Applications")) || user_applications.is_some_and(installed_under)
}

impl From<&DiskEntry> for DiskApplication {
    fn from(row: &DiskEntry) -> Self {
        Self {
            path: row.path.clone(),
            name: Path::new(&row.path)
                .file_stem()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| row.name.clone()),
            bundle_id: None,
            bundle_bytes: row.allocated_bytes,
            support_bytes: 0,
            associated_paths: vec![],
        }
    }
}
fn shallow_directory(path: &Path, root: &Path, root_is_home: bool) -> bool {
    path != root && (near_root_directory(path, root, root_is_home) || primary_application(path))
}
fn near_root_directory(path: &Path, root: &Path, root_is_home: bool) -> bool {
    let relative = path.strip_prefix(root).ok();
    let depth = relative.map_or(0, |p| p.components().count());
    let limit = if root_is_home {
        if relative
            .and_then(|path| path.components().next())
            .is_some_and(|part| part.as_os_str() == "Library")
        {
            3
        } else {
            1
        }
    } else if root == Path::new("/Applications") {
        1
    } else {
        2
    };
    depth <= limit
}
fn mark_index_limited(run: &Run) {
    if !run.index_limited.swap(true, Ordering::Relaxed) {
        if let Ok(mut s) = run.snapshot.lock() {
            issue(&mut s, Path::new(""), "index-limit",
                "Directory detail index reached its limit; scanning and summary byte totals continue for the full scope".into());
        }
    }
}
fn coverage_issues(run: &Run, scan: &DiskScan) -> bool {
    scan.issue_count
        > u64::from(run.index_limited.load(Ordering::Relaxed))
            + u64::from(run.shallow_limited.load(Ordering::Relaxed))
}
#[derive(Clone, Copy)]
struct Totals {
    allocated: u64,
    logical: u64,
    files: u64,
    directories: u64,
    complete: bool,
}
impl Default for Totals {
    fn default() -> Self {
        Self {
            allocated: 0,
            logical: 0,
            files: 0,
            directories: 0,
            complete: true,
        }
    }
}
impl Totals {
    fn directory_entry(self, path: &Path) -> DiskEntry {
        let mut row = new_entry(path, true);
        row.allocated_bytes = self.allocated;
        row.logical_bytes = self.logical;
        row.file_count = self.files;
        row.directory_count = self.directories;
        row.complete = self.complete;
        row
    }
    fn add_to_row(self, row: &mut DiskEntry) {
        row.allocated_bytes += self.allocated;
        row.logical_bytes += self.logical;
        row.file_count += self.files;
        row.directory_count += self.directories;
        row.complete &= self.complete;
    }
    fn merge(&mut self, other: Self) {
        self.allocated += other.allocated;
        self.logical += other.logical;
        self.files += other.files;
        self.directories += other.directories;
        self.complete &= other.complete;
    }
}
struct ClosedDirectory {
    path: PathBuf,
    totals: Totals,
    retained: bool,
}
// Created only for a frame with a shared descendant. A frame can release its
// descriptor immediately on EOF. Whoever supplies its last child finishes the
// row and propagates its exact inclusive total, with no worker waiting on one.
struct SplitParent {
    parent: Option<Arc<Self>>,
    state: Mutex<SplitState>,
}
#[derive(Default)]
struct SplitState {
    pending: usize,
    totals: Totals,
    closed: Option<ClosedDirectory>,
}
impl SplitParent {
    fn new(parent: Option<Arc<Self>>) -> Self {
        Self {
            parent,
            state: Mutex::new(SplitState::default()),
        }
    }
    fn reserve(&self) {
        self.state.lock().unwrap().pending += 1;
    }
    fn close(&self, mut directory: ClosedDirectory) -> Option<ClosedDirectory> {
        let mut state = self.state.lock().unwrap();
        if state.pending == 0 {
            directory.totals.merge(state.totals);
            Some(directory)
        } else {
            state.closed = Some(directory);
            None
        }
    }
    fn complete_child(&self, totals: Totals) -> Option<ClosedDirectory> {
        let mut state = self.state.lock().unwrap();
        state.totals.merge(totals);
        state.pending -= 1;
        if state.pending == 0 {
            if let Some(mut directory) = state.closed.take() {
                directory.totals.merge(state.totals);
                return Some(directory);
            }
        }
        None
    }
}
struct ActiveDirectory {
    reader: DirectoryFrame,
    rules: ChildRules,
    totals: Totals,
    retained: bool,
    split: Option<Arc<SplitParent>>,
    #[cfg(target_os = "macos")]
    anchor: Option<DescriptorAnchor>,
}
fn emit_directory(directory: ClosedDirectory, p: &mut Progress) -> Totals {
    let ClosedDirectory {
        path,
        totals,
        retained,
    } = directory;
    let primary_app = primary_application(&path);
    let shallow =
        path != p.root && (primary_app || near_root_directory(&path, &p.root, p.root_is_home));
    // Even an unindexed directory contributes its exact totals to its ancestors.
    if !retained && !shallow && !primary_app {
        return totals;
    }
    let row = totals.directory_entry(&path);
    if primary_app {
        p.app_candidates.push(DiskApplication::from(&row));
    }
    if retained {
        if shallow {
            retain_shallow(p, &path, row.clone());
        }
        p.completed.insert(row.path.clone(), row);
    } else if shallow {
        retain_shallow(p, &path, row);
    }
    totals
}
fn propagate_split(mut parent: Option<Arc<SplitParent>>, mut totals: Totals, p: &mut Progress) {
    while let Some(split) = parent {
        let Some(ready) = split.complete_child(totals) else {
            break;
        };
        totals = emit_directory(ready, p);
        parent = split.parent.clone();
    }
}
fn attach_split(
    stack: &mut [ActiveDirectory],
    mut parent: Option<Arc<SplitParent>>,
) -> Arc<SplitParent> {
    for (index, active) in stack.iter_mut().enumerate() {
        if active.split.is_none() {
            // At the job root the enqueue already reserved the incoming edge.
            // Each locally opened ancestor below it needs a new edge exactly once.
            if index != 0 {
                if let Some(parent) = &parent {
                    parent.reserve();
                }
            }
            active.split = Some(Arc::new(SplitParent::new(parent)));
        }
        parent = active.split.clone();
    }
    parent.expect("a share always has an open parent")
}

struct ScanWorker {
    dense: compact_tree::DenseCapture,
    shard: Option<compact_tree::Shard>,
    recorder: Option<incremental::Recorder>,
    layers: Vec<incremental::Layer>,
    scratch: PathBuf,
    home: Option<PathBuf>,
    largest_floor: Option<u64>,
}
impl ScanWorker {
    fn new(run: &Run) -> Self {
        Self {
            dense: Default::default(),
            shard: run
                .compact
                .recording
                .load(Ordering::Relaxed)
                .then(Default::default),
            recorder: run
                .recorder
                .lock()
                .ok()
                .and_then(|recorder| recorder.clone()),
            layers: Vec::new(),
            scratch: PathBuf::new(),
            home: home().ok(),
            largest_floor: None,
        }
    }
    fn layer(&self, path: &Path, meta: &InventoryMeta) -> Option<incremental::Layer> {
        self.recorder
            .as_ref()
            .map(|recorder| recorder.layer(path, meta))
    }
    fn close_layer(&mut self, layer: Option<incremental::Layer>) {
        if let Some(layer) = layer {
            self.layers.push(layer);
            if self.layers.len() >= INVENTORY_BATCH {
                self.flush_layers();
            }
        }
    }
    fn flush_layers(&mut self) {
        if let Some(recorder) = &self.recorder {
            if !self.layers.is_empty() {
                recorder.merge_batch(&mut self.layers);
            }
        }
    }
    fn progress(&self, root: &Path) -> Progress {
        Progress {
            root: root.to_path_buf(),
            current: root.to_path_buf(),
            root_is_home: self.home.as_deref() == Some(root),
            user_applications: self.home.as_deref().map(|path| path.join("Applications")),
            largest_floor: self.largest_floor,
            ..Progress::default()
        }
    }
    fn publish(&mut self, run: &Run, p: &mut Progress) {
        flush(run, p);
        p.issue_count = 0;
        self.largest_floor = p.largest_floor;
    }
}
fn scan_issue(
    run: &Run,
    recorder: Option<&incremental::Recorder>,
    p: &mut Progress,
    path: &Path,
    kind: &str,
    message: &str,
) {
    record_exclusion_with(run, recorder, path, kind, message);
    p.issue_count += 1;
    if p.issues.len() < MAX_ISSUES {
        p.issues.push(DiskIssue {
            path: string(path),
            kind: kind.into(),
            message: message.into(),
        });
    }
}
const CLOUD_MESSAGE: &str =
    "Skipped cloud storage or a dataless placeholder to avoid downloading content";
const MOUNT_MESSAGE: &str = "Skipped a different filesystem";
fn different_device(meta: &InventoryMeta, device: u64) -> bool {
    cfg!(unix) && meta.directory && (meta.mount || (device != 0 && meta.device != device))
}
// An admitted parent is already outside the excluded zones. For ASCII child
// names, only the boundary implied by the parent's components can change that
// decision. Non-ASCII names use the exact original Unicode policy.
struct ChildRules {
    cloud_boundary: bool,
    cache_name: Option<&'static std::ffi::OsStr>,
    privacy: Option<ChildPrivacy>,
}
struct ChildPrivacy {
    at_root: bool,
    at_home: bool,
    // At /Users, when it isn't itself the home prefix, only this user can pass.
    only_user: Option<String>,
    forbid_all: bool,
}
impl ChildRules {
    fn new(path: &Path, full: bool, home: Option<&Path>) -> Self {
        let privacy = (!full).then(|| {
            let parts = parts_for_home(path);
            let home_parts = home.map(parts_for_home).unwrap_or_default();
            let user_boundary = parts == ["users"] && !parts.starts_with(&home_parts);
            let only_user = match home_parts.as_slice() {
                [users, user] if user_boundary && users == "users" => Some(user.clone()),
                _ => None,
            };
            ChildPrivacy {
                at_root: parts.is_empty(),
                at_home: parts == home_parts,
                forbid_all: home.is_none() || (user_boundary && only_user.is_none()),
                only_user,
            }
        });
        Self {
            cloud_boundary: path.file_name().is_some_and(|part| part == "Library"),
            cache_name: internal_cache_paths().iter().find_map(|cache| {
                (cache.parent() == Some(path))
                    .then(|| cache.file_name())
                    .flatten()
            }),
            privacy,
        }
    }
    fn denies(&self, name: &std::ffi::OsStr, full_path: impl FnOnce() -> bool) -> bool {
        let Some(privacy) = &self.privacy else {
            return false;
        };
        if privacy.forbid_all {
            return true;
        }
        let name = name.as_encoded_bytes();
        if !name.is_ascii() {
            return full_path();
        }
        let matches = |value: &str| name.eq_ignore_ascii_case(value.as_bytes());
        let suffix = |value: &[u8]| {
            name.len() >= value.len()
                && name[name.len() - value.len()..].eq_ignore_ascii_case(value)
        };
        privacy
            .only_user
            .as_deref()
            .is_some_and(|name| !matches(name))
            || (privacy.at_root && PROTECTED_ROOT_COMPONENTS.iter().any(|name| matches(name)))
            || (privacy.at_home && PROTECTED_HOME_COMPONENTS.iter().any(|name| matches(name)))
            || suffix(b".photoslibrary")
            || suffix(b".photolibrary")
    }
}
struct ChildPath<'a> {
    parent: &'a Path,
    name: &'a std::ffi::OsStr,
    scratch: &'a mut PathBuf,
    joined: bool,
}
impl ChildPath<'_> {
    fn get(&mut self) -> &Path {
        if !self.joined {
            self.scratch.clear();
            self.scratch.push(self.parent);
            self.scratch.push(self.name);
            self.joined = true;
        }
        self.scratch
    }
}
enum ChildStep {
    Skip,
    Gap,
    File(Totals),
    Directory(PathBuf, InventoryMeta),
}
fn read_child(
    run: &Run,
    worker: &mut ScanWorker,
    p: &mut Progress,
    frame: &mut DirectoryFrame,
    rules: &ChildRules,
    seen: &Mutex<HardlinkOwners>,
    root_device: u64,
    update_current: bool,
) -> Option<ChildStep> {
    #[cfg(target_os = "macos")]
    let fd = frame.raw_fd();
    let DirectoryFrame {
        path: parent,
        reader,
        inventory,
        compact_id,
        dense_mark,
        ..
    } = frame;
    let mut exclude = |step| {
        worker.dense.discard(dense_mark);
        Some(step)
    };
    let child = match reader.next_child()? {
        Ok(child) => child,
        Err(error) => {
            scan_issue(
                run,
                worker.recorder.as_ref(),
                p,
                parent,
                "unreadable",
                &error.to_string(),
            );
            return exclude(ChildStep::Gap);
        }
    };
    let name = child.name.as_ref();
    // The parent already passed the cache and cloud checks. Only a newly
    // entered boundary can exclude this child. No PathBuf is built per leaf.
    if rules.cache_name == Some(name) {
        return exclude(ChildStep::Skip);
    }
    let mut path = ChildPath {
        parent,
        name,
        scratch: &mut worker.scratch,
        joined: false,
    };
    if rules.denies(name, || {
        worker
            .home
            .as_deref()
            .is_none_or(|home| protected_path_with_home(path.get(), home))
    }) {
        scan_issue(
            run,
            worker.recorder.as_ref(),
            p,
            path.get(),
            "permission-excluded",
            PERMISSION_MESSAGE,
        );
        return exclude(ChildStep::Gap);
    }
    let meta = match (child.error, child.metadata) {
        (Some(error), _) => Err(error),
        (None, Some(meta)) => Ok(meta),
        (None, None) => {
            #[cfg(target_os = "macos")]
            {
                bulk::metadata_at(fd, name)
            }
            #[cfg(not(target_os = "macos"))]
            {
                InventoryMeta::read(path.get())
            }
        }
    };
    let meta = match meta {
        Ok(meta) => meta,
        Err(error) => {
            scan_issue(
                run,
                worker.recorder.as_ref(),
                p,
                path.get(),
                "unreadable",
                &error.to_string(),
            );
            return exclude(ChildStep::Gap);
        }
    };
    if meta.dataless
        || (rules.cloud_boundary && (name == "CloudStorage" || name == "Mobile Documents"))
    {
        scan_issue(
            run,
            worker.recorder.as_ref(),
            p,
            path.get(),
            "cloud-excluded",
            CLOUD_MESSAGE,
        );
        return exclude(ChildStep::Gap);
    }
    if different_device(&meta, root_device) {
        scan_issue(
            run,
            worker.recorder.as_ref(),
            p,
            path.get(),
            "mount-excluded",
            MOUNT_MESSAGE,
        );
        return exclude(ChildStep::Gap);
    }
    if meta.directory {
        return Some(ChildStep::Directory(path.get().to_path_buf(), meta));
    }
    if let (Some(shard), Some(id)) = (&mut worker.shard, *compact_id) {
        worker.dense.file(dense_mark, name, &meta);
        shard.file(id, parent, name, &meta);
    }
    if let Some(layer) = inventory {
        layer.observe_child(name, &meta);
    }
    let (bytes, logical) = if cfg!(unix) && meta.links > 1 {
        attributed_bytes(&meta, path.get(), seen)
    } else {
        (meta.allocated, meta.logical)
    };
    if !run.file_details_full.load(Ordering::Relaxed) {
        record_file_detail(run, p, path.get(), bytes, logical);
    }
    if !meta.symlink
        && (meta.links <= 1 || bytes != 0 || logical != 0)
        && large_file_candidate(p, bytes)
    {
        record_large_file(p, path.get(), bytes, logical);
    }
    if update_current {
        p.current.clear();
        p.current.push(path.get());
    }
    p.files += 1;
    p.bytes += bytes;
    p.logical += logical;
    Some(ChildStep::File(Totals {
        allocated: bytes,
        logical,
        files: 1,
        ..Totals::default()
    }))
}

#[cfg(test)]
fn scan_job(run: &Run, path: &Path, root: &Path, seen: &Mutex<HardlinkOwners>, native: bool) {
    let mut worker = ScanWorker::new(run);
    scan_subtree(run, &mut worker, path, root, seen, native, None, None);
    worker.flush_layers();
}
#[cfg(test)]
fn scan_queued_subtree(
    run: &Run,
    job: &ScanJob,
    root: &Path,
    seen: &Mutex<HardlinkOwners>,
    native: bool,
) {
    let mut worker = ScanWorker::new(run);
    scan_subtree(
        run,
        &mut worker,
        &job.path,
        root,
        seen,
        native,
        Some(job),
        None,
    );
    worker.flush_layers();
}
fn scan_subtree(
    run: &Run,
    worker: &mut ScanWorker,
    job_path: &Path,
    root: &Path,
    seen: &Mutex<HardlinkOwners>,
    native: bool,
    job: Option<&ScanJob>,
    scheduler: Option<&ScanQueue>,
) {
    let native = native && run.allow_protected;
    let budget = scheduler.map(|queue| &queue.descriptors);
    let split_parent = job.and_then(|job| job.split_parent.clone());
    let mut p = worker.progress(root);
    let incomplete = Totals {
        complete: false,
        ..Totals::default()
    };
    let root_device = job.map_or_else(
        || InventoryMeta::read_with_budget(root, budget).map_or(0, |m| m.device),
        |job| job.root_device,
    );
    let start_depth = job.map_or(1, |job| job.depth);
    let live = split_parent.is_none() && job_path != root;
    let mut publish_live = live;
    let mut last = Instant::now();
    let mut completed_children = 0;
    let mut stack = Vec::<ActiveDirectory>::new();
    let mut next = None;
    if run.cancelled.load(Ordering::Relaxed) {
        propagate_split(split_parent, incomplete, &mut p);
        worker.publish(run, &mut p);
        return;
    }
    if internal_cache_path(job_path) {
        // Normally rejected before the job is enqueued.
        propagate_split(split_parent, Totals::default(), &mut p);
        worker.publish(run, &mut p);
        return;
    }
    let metadata = if scope_excluded(run, job_path) || scope_excluded(run, root) {
        scan_issue(
            run,
            worker.recorder.as_ref(),
            &mut p,
            job_path,
            "permission-excluded",
            PERMISSION_MESSAGE,
        );
        None
    } else {
        match job.map_or_else(
            || InventoryMeta::read_with_budget(job_path, budget),
            |job| Ok(job.metadata.clone()),
        ) {
            Ok(meta) if excluded(job_path) || meta.dataless => {
                scan_issue(
                    run,
                    worker.recorder.as_ref(),
                    &mut p,
                    job_path,
                    "cloud-excluded",
                    CLOUD_MESSAGE,
                );
                None
            }
            Ok(meta) if different_device(&meta, root_device) => {
                scan_issue(
                    run,
                    worker.recorder.as_ref(),
                    &mut p,
                    job_path,
                    "mount-excluded",
                    MOUNT_MESSAGE,
                );
                None
            }
            Ok(meta) => Some(meta),
            Err(error) => {
                scan_issue(
                    run,
                    worker.recorder.as_ref(),
                    &mut p,
                    job_path,
                    "unreadable",
                    &error.to_string(),
                );
                None
            }
        }
    };
    if let Some(meta) = metadata {
        next = Some((job_path.to_path_buf(), meta));
    } else {
        propagate_split(split_parent.clone(), incomplete, &mut p);
    }
    loop {
        if run.cancelled.load(Ordering::Relaxed) {
            if next.is_some() && stack.is_empty() {
                propagate_split(split_parent.clone(), incomplete, &mut p);
            }
            break;
        }
        if let Some((path, meta)) = next.take() {
            if !meta.directory {
                // Only direct test entrypoints can start on a file. There is
                // no verified containing layer for an independent file job.
                if let Some(recorder) = &worker.recorder {
                    recorder.mark_incomplete();
                }
                let (bytes, logical) = attributed_bytes(&meta, &path, seen);
                p.files += 1;
                p.bytes += bytes;
                p.logical += logical;
                record_file_detail(run, &mut p, &path, bytes, logical);
                if !meta.symlink && (meta.links <= 1 || bytes != 0 || logical != 0) {
                    record_large_file(&mut p, &path, bytes, logical);
                }
                break;
            }
            let depth = start_depth + stack.len();
            if depth <= SHARE_DEPTH && !stack.is_empty() {
                if let (Some(scheduler), Some(job)) = (scheduler, job) {
                    let shared = scheduler.try_share(run, || {
                        #[cfg(target_os = "macos")]
                        let anchor = {
                            let parent = stack.last_mut().unwrap();
                            if parent.anchor.is_none() {
                                // A split is optional. When all anchor slots
                                // are busy, continue DFS using this worker's
                                // guaranteed cursor reservation.
                                let slot = scheduler.descriptors.try_split_slot()?;
                                parent.anchor = parent.reader.anchor(Some(slot)).ok();
                            }
                            parent.anchor.as_ref()?.clone()
                        };
                        if let Some(shard) = &mut worker.shard {
                            let reader = &stack.last().unwrap().reader;
                            if let Some(id) = reader.compact_id {
                                shard.anchor(id, &reader.path);
                            }
                        }
                        let parent = attach_split(&mut stack, split_parent.clone());
                        parent.reserve();
                        if publish_live {
                            if let Some(row) = p.rows.remove(job_path) {
                                p.row_bytes -= entry_bytes(&row);
                            }
                            publish_live = false;
                        }
                        Some(ScanJob {
                            root_index: job.root_index,
                            root_device,
                            path: path.clone(),
                            metadata: meta.clone(),
                            depth,
                            split_parent: Some(parent),
                            #[cfg(target_os = "macos")]
                            parent: anchor,
                        })
                    });
                    if shared {
                        continue;
                    }
                }
            }
            let retained = run
                .index_budget
                .lock()
                .is_ok_and(|mut budget| budget.retain(&path, root, p.root_is_home));
            if !retained {
                mark_index_limited(run);
            }
            let totals = Totals {
                allocated: meta.allocated,
                directories: 1,
                ..Totals::default()
            };
            p.dirs += 1;
            p.bytes += meta.allocated;
            if stack.is_empty() && publish_live {
                let mut live_row = totals.directory_entry(&path);
                live_row.complete = false;
                retain_shallow(&mut p, job_path, live_row);
            } else if publish_live {
                if let Some(live_row) = p.rows.get_mut(job_path) {
                    live_row.allocated_bytes += meta.allocated;
                    live_row.directory_count += 1;
                }
            }
            let opened = if depth > MAX_DIRECTORY_HANDLES {
                Err(std::io::Error::other(
                    "Directory nesting exceeds the bounded 64-handle traversal limit",
                ))
            } else if let Some(parent) = stack.last() {
                parent.reader.open_child(&path, native, &meta)
            } else if let Some(job) = job {
                DirectoryFrame::open_job(job, native, budget)
            } else {
                DirectoryFrame::open_verified(&path, native, &meta, budget)
            };
            match opened {
                Ok(mut reader) => {
                    worker.begin_compact(
                        &mut reader,
                        &meta,
                        stack.last().and_then(|p| p.reader.compact_id),
                    );
                    reader.inventory = worker.layer(&path, &meta);
                    stack.push(ActiveDirectory {
                        reader,
                        rules: ChildRules::new(&path, run.allow_protected, worker.home.as_deref()),
                        totals,
                        retained,
                        split: None,
                        #[cfg(target_os = "macos")]
                        anchor: None,
                    });
                }
                Err(error) => {
                    scan_issue(
                        run,
                        worker.recorder.as_ref(),
                        &mut p,
                        &path,
                        "unreadable",
                        &error.to_string(),
                    );
                    let totals = emit_directory(
                        ClosedDirectory {
                            path,
                            totals: Totals {
                                complete: false,
                                ..totals
                            },
                            retained,
                        },
                        &mut p,
                    );
                    if let Some(parent) = stack.last_mut() {
                        worker.dense.discard(&mut parent.reader.dense_mark);
                        parent.totals.merge(totals);
                    } else {
                        propagate_split(split_parent.clone(), totals, &mut p);
                    }
                }
            }
            continue;
        }
        let Some(active) = stack.last_mut() else {
            break;
        };
        let publish_due = last.elapsed() >= Duration::from_millis(PUBLISH_MS as u64);
        match read_child(
            run,
            worker,
            &mut p,
            &mut active.reader,
            &active.rules,
            seen,
            root_device,
            publish_due,
        ) {
            Some(ChildStep::Skip) => {}
            Some(ChildStep::Gap) => active.totals.complete = false,
            Some(ChildStep::File(totals)) => {
                active.totals.merge(totals);
                if publish_live {
                    if let Some(row) = p.rows.get_mut(job_path) {
                        totals.add_to_row(row);
                    }
                }
            }
            Some(ChildStep::Directory(path, meta)) => next = Some((path, meta)),
            None => {
                close_directory(
                    run,
                    worker,
                    &mut stack,
                    split_parent.as_ref(),
                    &mut p,
                    false,
                );
                if stack.len() == 1 {
                    completed_children += 1;
                    if completed_children == 2
                        || (completed_children <= EARLY_DIRECTORY_ROWS
                            && last.elapsed() >= Duration::from_millis(EARLY_DIRECTORY_MS as u64))
                    {
                        worker.publish(run, &mut p);
                        last = Instant::now();
                        continue;
                    }
                }
            }
        }
        if publish_due {
            worker.publish(run, &mut p);
            last = Instant::now();
        }
    }
    while !stack.is_empty() {
        close_directory(run, worker, &mut stack, split_parent.as_ref(), &mut p, true);
    }
    // The live row may not be shallow enough for emit_directory to replace.
    if live && !shallow_directory(job_path, root, p.root_is_home) {
        p.rows.remove(job_path);
    }
    worker.publish(run, &mut p);
}
fn close_directory(
    run: &Run,
    worker: &mut ScanWorker,
    stack: &mut Vec<ActiveDirectory>,
    job_parent: Option<&Arc<SplitParent>>,
    p: &mut Progress,
    cancelled: bool,
) {
    let ActiveDirectory {
        mut reader,
        mut totals,
        retained,
        split,
        ..
    } = stack.pop().unwrap();
    if cancelled {
        worker.dense.discard(&mut reader.dense_mark);
    } else {
        worker.close_compact(run, &mut reader);
        worker.close_layer(reader.inventory.take());
    }
    totals.complete &= !cancelled;
    let directory = ClosedDirectory {
        path: reader.path,
        totals,
        retained,
    };
    if let Some(split) = split {
        if let Some(ready) = split.close(directory) {
            let totals = emit_directory(ready, p);
            propagate_split(split.parent.clone(), totals, p);
        }
    } else {
        let totals = emit_directory(directory, p);
        if let Some(parent) = stack.last_mut() {
            parent.totals.merge(totals);
        } else {
            propagate_split(job_parent.cloned(), totals, p);
        }
    }
}
// Only multiply linked non-directories need a ledger. Workers initially charge
// the first encounter, then finalization moves that charge to a stable path.
type HardlinkOwners = HashMap<(u64, u64), HardlinkOwner>;
struct HardlinkOwner {
    first: PathBuf,
    canonical: PathBuf,
    allocated: u64,
    logical: u64,
    symlink: bool,
}
fn attributed_bytes(meta: &InventoryMeta, path: &Path, seen: &Mutex<HardlinkOwners>) -> (u64, u64) {
    #[cfg(unix)]
    if !meta.directory && meta.links > 1 {
        let mut owners = seen.lock().unwrap_or_else(|e| e.into_inner());
        match owners.entry((meta.device, meta.inode)) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if path < entry.get().canonical.as_path() {
                    entry.get_mut().canonical = path.to_path_buf();
                }
                return (0, 0);
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(HardlinkOwner {
                    first: path.to_path_buf(),
                    canonical: path.to_path_buf(),
                    allocated: meta.allocated,
                    logical: meta.logical,
                    symlink: meta.symlink,
                });
            }
        }
    }
    (meta.allocated, meta.logical)
}

fn normalize_hardlink_ownership(run: &Run, seen: &Mutex<HardlinkOwners>, roots: &[PathBuf]) {
    let owners = seen.lock().unwrap_or_else(|e| e.into_inner());
    if owners.is_empty() {
        return;
    }
    // Follow the same snapshot -> index lock order as progress publication.
    let Ok(mut snapshot) = run.snapshot.lock() else {
        return;
    };
    let Ok(mut index) = run.index.lock() else {
        return;
    };
    let rows: HashMap<_, _> = snapshot
        .entries
        .iter()
        .enumerate()
        .filter(|(_, row)| row.kind != "file")
        .map(|(position, row)| (row.path.clone(), position))
        .collect();
    let applications: HashMap<_, _> = snapshot
        .applications
        .iter()
        .enumerate()
        .map(|(position, app)| (app.path.clone(), position))
        .collect();
    let mut adjust = |path: &Path, owner: &HardlinkOwner, add: bool| {
        let key = string(path);
        let update = |value: &mut u64, bytes: u64| {
            *value = if add {
                value.saturating_add(bytes)
            } else {
                value.saturating_sub(bytes)
            };
        };
        if let Some(row) = Arc::make_mut(&mut index.rows).get_mut(&key) {
            update(&mut row.allocated_bytes, owner.allocated);
            update(&mut row.logical_bytes, owner.logical);
        }
        if let Some(&position) = rows.get(&key) {
            let row = &mut snapshot.entries[position];
            update(&mut row.allocated_bytes, owner.allocated);
            update(&mut row.logical_bytes, owner.logical);
        }
        if let Some(&position) = applications.get(&key) {
            update(
                &mut snapshot.applications[position].bundle_bytes,
                owner.allocated,
            );
        }
    };
    for owner in owners
        .values()
        .filter(|owner| owner.first != owner.canonical)
    {
        for (path, other, add) in [
            (&owner.first, &owner.canonical, false),
            (&owner.canonical, &owner.first, true),
        ] {
            for ancestor in path
                .parent()
                .into_iter()
                .flat_map(Path::ancestors)
                .take_while(|ancestor| roots.iter().any(|root| ancestor.starts_with(root)))
            {
                // Common ancestors already have the one charge they should retain.
                if !other.starts_with(ancestor) {
                    adjust(ancestor, owner, add);
                }
            }
        }
    }
    // Every retained name stays represented, but only the deterministic owner
    // carries bytes. Never insert an omitted path beyond the detail allowance.
    if let Ok(mut details) = run.file_details.lock() {
        for owner in owners.values() {
            if let Some(value) = details.rows.get_mut(&string(&owner.first)) {
                *value = (0, 0);
            }
            if let Some(value) = details.rows.get_mut(&string(&owner.canonical)) {
                *value = (owner.allocated, owner.logical);
            }
        }
    }
    // Keep only one sampled path per hardlink identity, including when the
    // incremental recorder declined to retain a complete filesystem index.
    let first_paths: HashSet<_> = owners.values().map(|owner| owner.first.as_path()).collect();
    let mut largest: Vec<_> = snapshot
        .entries
        .iter()
        .filter(|row| row.kind == "file" && !first_paths.contains(Path::new(&row.path)))
        .cloned()
        .collect();
    largest.sort_unstable_by(|a, b| {
        b.allocated_bytes
            .cmp(&a.allocated_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });
    for owner in owners.values().filter(|owner| !owner.symlink) {
        let mut row = new_entry(&owner.canonical, false);
        row.allocated_bytes = owner.allocated;
        row.logical_bytes = owner.logical;
        row.file_count = 1;
        row.complete = true;
        let position = largest.partition_point(|entry| {
            entry.allocated_bytes > row.allocated_bytes
                || (entry.allocated_bytes == row.allocated_bytes && entry.path < row.path)
        });
        if position < MAX_LARGE_FILES {
            largest.insert(position, row);
            largest.truncate(MAX_LARGE_FILES);
        }
    }
    snapshot.entries.retain(|row| row.kind != "file");
    snapshot.entries.extend(largest);
}

fn record_exclusion_with(
    run: &Run,
    recorder: Option<&incremental::Recorder>,
    path: &Path,
    kind: &str,
    message: &str,
) {
    run.compact.exclude(path, kind, message);
    if kind == "unreadable" {
        // This must survive the bounded issue list and an absent optional index.
        run.measurement_gap.store(true, Ordering::Relaxed);
    }
    if let Some(recorder) = recorder {
        recorder.exclude(path, kind, message);
    }
}
#[cfg(test)]
fn record_exclusion(run: &Run, path: &Path, kind: &str, message: &str) {
    let recorder = run.recorder.lock().unwrap();
    record_exclusion_with(run, recorder.as_ref(), path, kind, message);
}

fn scan_with_incremental(
    run: Arc<Run>,
    roots: Vec<PathBuf>,
    workers: usize,
    key: &str,
    force_full: bool,
) {
    // Unmanaged audits and portable builds retain the SQLite implementation.
    if cfg!(target_os = "macos") && run.managed {
        compact_tree::scan(run, roots, workers, key, force_full);
        return;
    }
    let path = cache_file(key).map(|path| path.with_extension("index.sqlite"));
    let mut session = path.as_deref().and_then(|path| {
        incremental::Session::begin_audit(
            path,
            &format!("{INDEX_POLICY_VERSION}\n{key}"),
            &roots,
            run.allow_protected,
            configured_cache_limit() * MIB / 2,
            !force_full,
        )
        .ok()
    });
    if let Some(session) = &session {
        if !force_full && !session.has_baseline() {
            if let Ok(mut s) = run.snapshot.lock() {
                s.fallback_reason = Some(
                    "No compatible index was retained; a full metadata audit establishes it".into(),
                );
            }
        }
        *run.recorder.lock().unwrap() = Some(session.recorder());
    }
    // A portable audit cannot assume that an event service is present.
    let traversed = scan_roots_with_workers(run.clone(), roots, workers);
    if let Ok(mut target) = run.recorder.lock() {
        *target = None;
    }
    if !traversed {
        return;
    }
    let mut reused_store_rows = false;
    if let Some(session) = &mut session {
        match session.finish_audit(&run) {
            Ok(Some(commit)) => {
                reused_store_rows = commit.diagnostics.reused_directories > 0;
                if let Ok(mut s) = run.snapshot.lock() {
                    s.fallback_reason = commit.persistence_error;
                }
            }
            Ok(None) => {
                if let Ok(mut s) = run.snapshot.lock() {
                    s.fallback_reason = Some(
                        "The complete index could not be retained; metadata was fully measured"
                            .into(),
                    );
                }
            }
            Err(_) => {
                if let Ok(mut s) = run.snapshot.lock() {
                    s.fallback_reason = Some(
                        "The reusable index is unavailable; metadata was fully measured".into(),
                    );
                }
            }
        }
    }
    if let Ok(mut s) = run.snapshot.lock() {
        s.application_inventory_complete = !run.cancelled.load(Ordering::Relaxed);
        s.status = if run.cancelled.load(Ordering::Relaxed) {
            "cancelled"
        } else {
            "complete"
        }
        .into();
        s.scan_method = if reused_store_rows {
            "validated-reuse"
        } else {
            "full"
        }
        .into();
        s.freshness = if s.status == "complete" && !run.measurement_gap.load(Ordering::Relaxed) {
            "verified"
        } else {
            "partial"
        }
        .into();
        s.coverage_complete &= s.status == "complete";
        s.updated_at_ms = now_ms();
        s.elapsed_ms = s.updated_at_ms.saturating_sub(s.started_at_ms);
        s.current_path.clear();
        if let Ok(index) = run.index.lock() {
            s.treemap_entries = treemap_projection(&s, &index, &s.entries);
        }
    }
}

fn large_file_candidate(p: &Progress, bytes: u64) -> bool {
    p.largest_floor.is_none_or(|floor| bytes > floor)
        && (p.largest.len() < MAX_LARGE_FILES
            || p.largest
                .last()
                .is_some_and(|entry| bytes > entry.allocated_bytes))
}
fn record_large_file(p: &mut Progress, path: &Path, bytes: u64, logical: u64) {
    if !large_file_candidate(p, bytes) {
        return;
    }
    let mut row = new_entry(path, false);
    row.allocated_bytes = bytes;
    row.logical_bytes = logical;
    row.file_count = 1;
    row.complete = true;
    let position = p
        .largest
        .partition_point(|entry| entry.allocated_bytes >= bytes);
    p.largest.insert(position, row);
    p.largest.truncate(MAX_LARGE_FILES);
}

/// Direct root files are measured by producers, leaving workers free to take
/// subtrees. The callback can wait for queue capacity without retaining the
/// root's whole set of children in memory.
fn queue_root(
    run: &Run,
    root: &Path,
    seen: &Mutex<HardlinkOwners>,
    root_index: usize,
    budget: Option<&Arc<ScanBudget>>,
    mut submit: impl FnMut(ScanJob) -> bool,
) {
    let mut worker = ScanWorker::new(run);
    let mut p = worker.progress(root);
    let report = |worker: &ScanWorker, path: &Path, kind: &str, message: String| {
        record_exclusion_with(run, worker.recorder.as_ref(), path, kind, &message);
        if let Ok(mut s) = run.snapshot.lock() {
            issue(&mut s, path, kind, message);
        }
    };
    if internal_cache_path(root) {
        return;
    }
    if scope_excluded(run, root) {
        report(
            &worker,
            root,
            "permission-excluded",
            PERMISSION_MESSAGE.into(),
        );
        return;
    }
    let meta = match InventoryMeta::read_with_budget(root, budget) {
        Ok(meta) if meta.directory => meta,
        Ok(_) => {
            report(
                &worker,
                root,
                "unreadable",
                "Scan root is no longer a directory".into(),
            );
            return;
        }
        Err(error) => {
            report(&worker, root, "unreadable", error.to_string());
            return;
        }
    };
    if excluded(root) || meta.dataless {
        report(
            &worker,
            root,
            "cloud-excluded",
            "Cloud storage is excluded to avoid content downloads".into(),
        );
        return;
    }
    let mut children = match DirectoryFrame::open_verified(root, run.allow_protected, &meta, budget)
    {
        Ok(children) => children,
        Err(error) => {
            report(&worker, root, "unreadable", error.to_string());
            return;
        }
    };
    #[cfg(target_os = "macos")]
    let anchor = match children.anchor(budget.map(ScanBudget::reserved_slot)) {
        Ok(anchor) => anchor,
        Err(error) => {
            report(&worker, root, "unreadable", error.to_string());
            return;
        }
    };
    // No root counters, retained rows or inventory layers are published until
    // the opened descriptor proves the identity checked before opening it.
    if let Ok(mut s) = run.snapshot.lock() {
        s.allocated_bytes += meta.allocated;
        s.scanned_directories += 1;
        let mut row = new_entry(root, true);
        row.allocated_bytes = meta.allocated;
        row.directory_count = 1;
        if let Ok(mut index) = run.index.lock() {
            index.insert(row.path.clone(), row.clone());
        }
        s.entries.push(row);
    }
    worker.begin_compact(&mut children, &meta, None);
    children.inventory = worker.layer(root, &meta);
    let rules = ChildRules::new(root, run.allow_protected, worker.home.as_deref());
    let mut last = Instant::now();
    let mut done = false;
    while !run.cancelled.load(Ordering::Relaxed) {
        let next = read_child(
            run,
            &mut worker,
            &mut p,
            &mut children,
            &rules,
            seen,
            meta.device,
            false,
        );
        match next {
            Some(ChildStep::Directory(path, metadata)) => {
                let job = ScanJob {
                    root_index,
                    path,
                    metadata,
                    root_device: meta.device,
                    depth: 1,
                    split_parent: None,
                    #[cfg(target_os = "macos")]
                    parent: anchor.clone(),
                };
                if !submit(job) {
                    break;
                }
            }
            None => {
                done = true;
                break;
            }
            _ => {}
        }
        if p.files as usize >= FILE_BATCH_SIZE
            || last.elapsed() >= Duration::from_millis(PUBLISH_MS as u64)
        {
            worker.publish(run, &mut p);
            last = Instant::now();
        }
    }
    if p.files != 0 || p.issue_count != 0 {
        worker.publish(run, &mut p);
    }
    if done {
        worker.close_compact(run, &mut children);
        if let Some(shard) = &mut worker.shard {
            shard.finish(run);
        }
        worker.close_layer(children.inventory.take());
        worker.flush_layers();
    } else {
        worker.dense.discard(&mut children.dense_mark);
    }
}

#[derive(Default)]
struct ScanQueueState {
    jobs: VecDeque<ScanJob>,
    producers: usize,
    in_flight: usize,
    aborted: bool,
}
struct ScanQueue {
    state: Mutex<ScanQueueState>,
    descriptors: Arc<ScanBudget>,
    ready: Condvar,
    space: Condvar,
    idle: AtomicUsize,
    #[cfg(test)]
    shares: AtomicUsize,
}
impl ScanQueue {
    fn new(producers: usize, descriptors: Arc<ScanBudget>) -> Self {
        Self {
            state: Mutex::new(ScanQueueState {
                producers,
                ..ScanQueueState::default()
            }),
            descriptors,
            ready: Condvar::new(),
            space: Condvar::new(),
            idle: AtomicUsize::new(0),
            #[cfg(test)]
            shares: AtomicUsize::new(0),
        }
    }
    fn submit_root(&self, run: &Run, job: ScanJob, prefer: bool) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        while state.jobs.len() >= QUEUED_JOBS
            && !state.aborted
            && !run.cancelled.load(Ordering::Relaxed)
        {
            state = self
                .space
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
        if state.aborted || run.cancelled.load(Ordering::Relaxed) {
            return false;
        }
        if prefer {
            state.jobs.push_front(job);
        } else {
            state.jobs.push_back(job);
        }
        self.ready.notify_one();
        true
    }
    fn try_share(&self, run: &Run, job: impl FnOnce() -> Option<ScanJob>) -> bool {
        if self.idle.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.aborted
            || run.cancelled.load(Ordering::Relaxed)
            || state.jobs.len() >= QUEUED_JOBS.min(self.idle.load(Ordering::Relaxed))
        {
            return false;
        }
        let Some(job) = job() else {
            return false;
        };
        // Push stolen work at the front to deliver it promptly to the waiter.
        // Producers keep normal FIFO enumeration order.
        state.jobs.push_front(job);
        #[cfg(test)]
        self.shares.fetch_add(1, Ordering::Relaxed);
        self.ready.notify_one();
        true
    }
    fn take(&self) -> Option<InFlight<'_>> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            if state.aborted {
                return None;
            }
            if let Some(job) = state.jobs.pop_front() {
                state.in_flight += 1;
                self.space.notify_one();
                return Some(InFlight { job, queue: self });
            }
            if state.producers == 0 && state.in_flight == 0 {
                return None;
            }
            self.idle.fetch_add(1, Ordering::Relaxed);
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
            self.idle.fetch_sub(1, Ordering::Relaxed);
        }
    }
    fn finish(&self, producer: bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if producer {
            state.producers -= 1;
        } else {
            state.in_flight -= 1;
        }
        if std::thread::panicking() {
            state.aborted = true;
            self.space.notify_all();
        }
        if state.aborted || (state.producers == 0 && state.in_flight == 0) {
            self.ready.notify_all();
        }
    }
}
struct InFlight<'a> {
    job: ScanJob,
    queue: &'a ScanQueue,
}
impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.queue.finish(false);
    }
}
struct RootProducer<'a>(&'a ScanQueue);
impl Drop for RootProducer<'_> {
    fn drop(&mut self) {
        self.0.finish(true);
    }
}

#[cfg(test)]
fn scan_roots(run: Arc<Run>, roots: Vec<PathBuf>) {
    scan_roots_with_workers(run, roots, scan_workers());
}

fn traverse_roots(
    run: &Run,
    roots: &[PathBuf],
    seen: &Mutex<HardlinkOwners>,
    descriptors: Arc<ScanBudget>,
) {
    // Under extreme FD pressure use cohorts. Fully drain and release one
    // queue's pinned roots before starting any producer from the next batch.
    let multiple_roots = roots.len() > 1;
    for batch in roots.chunks(descriptors.root_batch()) {
        if run.cancelled.load(Ordering::Relaxed) {
            break;
        }
        let queue = &ScanQueue::new(batch.len(), descriptors.clone());
        std::thread::scope(|scope| {
            for _ in 0..descriptors.workers() {
                scope.spawn(move || scan_queue(run, batch, seen, queue));
            }
            for (index, root) in batch.iter().enumerate() {
                scope.spawn(move || {
                    let _producer = RootProducer(queue);
                    // Preserve early app attribution without a separate set of workers.
                    let prefer = multiple_roots && root == Path::new("/Applications");
                    queue_root(run, root, seen, index, Some(&queue.descriptors), |job| {
                        queue.submit_root(run, job, prefer)
                    });
                });
            }
        });
    }
}

fn scan_queue(run: &Run, roots: &[PathBuf], seen: &Mutex<HardlinkOwners>, queue: &ScanQueue) {
    let mut worker = ScanWorker::new(run);
    while let Some(task) = queue.take() {
        let job = &task.job;
        scan_subtree(
            run,
            &mut worker,
            &job.path,
            &roots[job.root_index],
            seen,
            true,
            Some(job),
            Some(queue),
        );
    }
    worker.flush_layers();
    if let Some(shard) = &mut worker.shard {
        shard.finish(run);
    }
}

fn scan_roots_with_workers(run: Arc<Run>, roots: Vec<PathBuf>, workers: usize) -> bool {
    let seen = Mutex::new(HardlinkOwners::new());
    match ScanBudget::acquire(roots.len(), workers, &run.cancelled) {
        Ok(Some(descriptors)) => traverse_roots(&run, &roots, &seen, descriptors),
        Ok(None) => {}
        Err(error) => {
            run.measurement_gap.store(true, Ordering::Relaxed);
            if let Ok(mut s) = run.snapshot.lock() {
                s.status = "failed".into();
                s.freshness = "partial".into();
                s.coverage_complete = false;
                s.updated_at_ms = now_ms();
                s.elapsed_ms = s.updated_at_ms.saturating_sub(s.started_at_ms);
                issue(&mut s, Path::new(""), "scan-failed", error);
            }
            return false;
        }
    }
    normalize_hardlink_ownership(&run, &seen, &roots);
    if let Ok(mut s) = run.snapshot.lock() {
        let complete = !coverage_issues(&run, &s) && !run.cancelled.load(Ordering::Relaxed);
        for root in &roots {
            if let Some(row) = s.entries.iter_mut().find(|e| e.path == string(root)) {
                row.complete = complete;
            }
        }
        s.updated_at_ms = now_ms();
        s.elapsed_ms = s.updated_at_ms.saturating_sub(s.started_at_ms);
        s.current_path.clear();
        s.entries
            .sort_by_key(|e| std::cmp::Reverse(e.allocated_bytes));
    }
    // Reading Info.plist never reads app executables or user documents. Cancellable between apps.
    let applications = application_attribution(&run);
    if let Ok(mut s) = run.snapshot.lock() {
        s.applications = applications;
        s.application_inventory_complete = !run.cancelled.load(Ordering::Relaxed);
        s.status = if run.cancelled.load(Ordering::Relaxed) {
            "cancelled"
        } else if run.managed {
            "running"
        } else {
            "complete"
        }
        .into();
        s.coverage_complete = !run.cancelled.load(Ordering::Relaxed) && !coverage_issues(&run, &s);
        if !run.managed {
            s.freshness = if s.status == "complete" && !run.measurement_gap.load(Ordering::Relaxed)
            {
                "verified"
            } else {
                "partial"
            }
            .into();
        }
        if let Ok(mut index) = run.index.lock() {
            for root in &roots {
                if let Some(row) = s.entries.iter().find(|e| e.path == string(root)) {
                    index.insert(row.path.clone(), row.clone());
                }
            }
        }
        run.index_complete.store(
            !run.cancelled.load(Ordering::Relaxed) && !run.index_limited.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        s.updated_at_ms = now_ms();
        s.elapsed_ms = s.updated_at_ms.saturating_sub(s.started_at_ms);
        if !run.managed {
            if let Ok(index) = run.index.lock() {
                s.treemap_entries = treemap_projection(&s, &index, &s.entries);
            }
        }
    }
    true
}
fn bundle_id(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    const LIMIT: u64 = 16 * 1024 * 1024;
    let contents = path.join("Contents");
    let info_path = contents.join("Info.plist");
    for component in [path, contents.as_path()] {
        let metadata = fs::symlink_metadata(component).ok()?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() || placeholder(&metadata) {
            return None;
        }
    }
    let metadata = fs::symlink_metadata(&info_path).ok()?;
    if !metadata.is_file() || placeholder(&metadata) || metadata.len() > LIMIT {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(&info_path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || placeholder(&opened) || opened.len() > LIMIT {
        return None;
    }
    let mut data = Vec::with_capacity(opened.len() as usize);
    (&mut file).take(LIMIT + 1).read_to_end(&mut data).ok()?;
    if data.len() as u64 > LIMIT {
        return None;
    }
    let id = match plist::bundle_identifier(&data) {
        plist::PlistLookup::Recognized(value) => value?,
        plist::PlistLookup::Unsupported => {
            // Use the descriptor already checked above. Don't re-resolve a
            // bundle path or a plist that could have become a symlink.
            file.seek(SeekFrom::Start(0)).ok()?;
            let output = crate::processes::bounded_output(
                Command::new("/usr/bin/plutil")
                    .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-", "-"])
                    .stdin(std::process::Stdio::from(file)),
                Duration::from_secs(2),
            )
            .ok()?;
            if !output.status.success() {
                return None;
            }
            String::from_utf8(output.stdout).ok()?
        }
    };
    let id = id.trim();
    (!id.is_empty() && id.len() < 256 && !id.contains('/') && !id.contains(".."))
        .then(|| id.to_owned())
}
fn application_attribution(run: &Run) -> Vec<DiskApplication> {
    let Ok((entries, candidates)) = run
        .snapshot
        .lock()
        .map(|s| (s.entries.clone(), s.applications.clone()))
    else {
        return vec![];
    };
    attribute_applications(run, &entries, candidates, true)
}

// A support directory can appear or disappear independently of an installed
// bundle. Reuse its last verified identifier when only the associations change.
fn attribute_applications(
    run: &Run,
    entries: &[DiskEntry],
    mut candidates: Vec<DiskApplication>,
    read_identifiers: bool,
) -> Vec<DiskApplication> {
    let Ok(home) = home() else {
        return vec![];
    };
    let user_applications = home.join("Applications");
    let mut seen = candidates
        .iter()
        .map(|app| app.path.clone())
        .collect::<HashSet<_>>();
    // App candidates are recorded at directory close, independently of the
    // shallow summary budget. Include a scan root if it is itself a bundle.
    candidates.extend(
        entries
            .iter()
            .filter(|entry| {
                entry.kind == "application" && primary_application(Path::new(&entry.path))
            })
            .filter(|entry| seen.insert(entry.path.clone()))
            .map(DiskApplication::from),
    );
    let (mut installed, mut copies): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|app| installed_application(Path::new(&app.path), Some(&user_applications)));
    installed.sort_by_key(|app| std::cmp::Reverse(app.bundle_bytes));
    copies.sort_by_key(|app| std::cmp::Reverse(app.bundle_bytes));
    let measured = entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.allocated_bytes))
        .collect::<HashMap<_, _>>();
    let mut result = vec![];
    let candidates = installed
        .into_iter()
        .take(MAX_APPLICATIONS)
        .map(|app| (app, true))
        .chain(
            copies
                .into_iter()
                .take(MAX_APPLICATIONS)
                .map(|app| (app, false)),
        );
    for (mut app, installed) in candidates {
        if run.cancelled.load(Ordering::Relaxed) {
            break;
        }
        if installed && read_identifiers {
            app.bundle_id = bundle_id(Path::new(&app.path));
        }
        app.associated_paths.clear();
        app.support_bytes = 0;
        let mut names = vec![app.name.as_str()];
        if let Some(id) = &app.bundle_id {
            names.push(id);
        }
        names.sort();
        names.dedup();
        for dirname in names {
            for group in ["Application Support", "Containers"] {
                let associated_path = string(&home.join("Library").join(group).join(dirname));
                if let Some(&bytes) = measured.get(associated_path.as_str()) {
                    app.support_bytes += bytes;
                    app.associated_paths.push(associated_path);
                }
            }
        }
        result.push(app);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let p = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "macdisk-{}-{}-{unique}",
                std::process::id(),
                now_ms()
            ));
        fs::create_dir_all(p.join("nested/child")).unwrap();
        fs::write(p.join("nested/child/data"), vec![1u8; 16384]).unwrap();
        p
    }
    pub(super) fn fixture_run(root: &Path) -> Arc<Run> {
        let t = now_ms();
        Arc::new(Run {
            allow_protected: true,
            snapshot: Mutex::new(DiskScan {
                scan_id: "fixture".into(),
                status: "running".into(),
                roots: vec![string(root)],
                started_at_ms: t,
                updated_at_ms: t,
                elapsed_ms: 0,
                scanned_files: 0,
                scanned_directories: 0,
                allocated_bytes: 0,
                logical_bytes: 0,
                current_path: String::new(),
                entries: vec![],
                treemap_entries: vec![],
                applications: vec![],
                application_copies_truncated: false,
                application_inventory_complete: false,
                issues: vec![],
                issue_count: 0,
                cache_hit: false,
                cache_age_ms: 0,
                coverage_complete: false,
                scope_note: scope_note(),
                source_roots: None,
                view_path: None,
                view_detail_complete: false,
                index_policy_version: INDEX_POLICY_VERSION,
                source_scan_id: None,
                scan_method: "full".into(),
                freshness: "updating".into(),
                history_save_failed: false,
                fallback_reason: None,
            }),
            cancelled: AtomicBool::new(false),
            measurement_gap: AtomicBool::new(false),
            index: Mutex::new(DirectoryIndex::new().into()),
            lazy_index: OnceLock::new(),
            file_details: Mutex::new(FileDetails::default()),
            file_details_full: AtomicBool::new(false),
            file_detail_limit_mib: configured_cache_limit(),
            index_complete: AtomicBool::new(false),
            index_budget: Mutex::new(IndexBudget::default()),
            index_limited: AtomicBool::new(false),
            shallow_limited: AtomicBool::new(false),
            finalization: Mutex::new(()),
            finalized: AtomicBool::new(false),
            managed: false,
            compact: compact_tree::State::default(),
            recorder: Mutex::new(None),
        })
    }
    #[test]
    fn resident_adjacency_matches_full_projection_with_missing_ancestors_and_replacements() {
        let root = "/fixture";
        let run = fixture_run(Path::new(root));
        let mut source = run.snapshot.lock().unwrap();
        source.status = "complete".into();
        let mut summary = treemap_test_row(root, 500, true);
        summary.directory_count = 6;
        summary.file_count = 7;
        source.entries.push(summary.clone());
        // A live shallow row can exist even when the index clipped it.
        let mut child = treemap_test_row("/fixture/child", 110, true);
        child.directory_count = 5;
        source.entries.push(child);
        let mut sample = new_entry(Path::new("/fixture/child/grand/file"), false);
        sample.allocated_bytes = 13;
        source.entries.push(sample);
        for path in ["/fixture/child/grand", "/unrelated"] {
            source.issues.push(DiskIssue {
                path: path.into(),
                kind: "unreadable".into(),
                message: "fixture issue".into(),
            });
        }
        let mut index = run.index.lock().unwrap();
        // The live root summary must win over its initially indexed inode.
        let old = treemap_test_row(root, 1, true);
        index.insert(old.path.clone(), old);
        for (path, bytes) in [
            ("/fixture/child/grand", 90),
            ("/fixture/child/grand/third", 20),
            ("/fixture/child/grand/third/fourth", 10),
            ("/fixture/missing/orphan/high-bytes", 9_999),
            ("/unrelated/large", 8_888),
        ] {
            index.insert(path.into(), treemap_test_row(path, bytes, true));
        }
        for _ in 0..2 {
            let view = snapshot_view_rows(&source, Path::new(root), &index, false).unwrap();
            let baseline = treemap_extra_rows(
                &view.roots,
                &view.entries,
                index
                    .values()
                    .chain(source.entries.iter().filter(|row| row.kind == "file")),
            );
            assert_eq!(
                serde_json::to_value(&view.treemap_entries).unwrap(),
                serde_json::to_value(&baseline).unwrap()
            );
            assert_eq!(
                view.entries
                    .iter()
                    .map(|row| row.path.as_str())
                    .collect::<Vec<_>>(),
                [root, "/fixture/child", "/fixture/child/grand"]
            );
            assert_eq!(
                (
                    view.allocated_bytes,
                    view.scanned_files,
                    view.scanned_directories
                ),
                (500, 7, 6)
            );
            assert_eq!(view.issues.len(), 1);
            assert!(view.view_detail_complete);
            // Replacing a finalized row cannot insert another adjacency edge.
            let path = "/fixture/child/grand";
            index.insert(path.into(), treemap_test_row(path, 99, true));
            assert_eq!(index.children("/fixture/child").count(), 1);
        }
        source.entries.clear();
        index.remove(root);
        index.insert("legacy-key".into(), summary);
        let view = snapshot_view_rows(&source, Path::new(root), &index, false).unwrap();
        assert_eq!(view.allocated_bytes, 500);
    }

    #[test]
    #[cfg(unix)]
    fn native_capacity_matches_df_units_and_missing_path_fails() {
        let root = fixture();
        let (total, available) = filesystem_capacity(&root).unwrap();
        let output = crate::processes::bounded_output(
            Command::new("/bin/df").arg("-kP").arg(&root),
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let blocks = text
            .lines()
            .last()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert_eq!(total, blocks * 1024);
        assert!(available <= total);
        assert!(filesystem_capacity(&root.join("missing")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn live_bulk_page_matches_descriptor_listing_for_files_dirs_and_links() {
        use std::os::unix::fs::symlink;
        let root = fixture();
        let file = root.join("a.bin");
        fs::write(&file, [0x5a; 8192]).unwrap();
        fs::hard_link(&file, root.join("b.bin")).unwrap();
        symlink(&file, root.join("alias")).unwrap();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let device = source_device(&run, &root).unwrap();
        let mut portable = DirectoryFrame::open_layer(&root, device).unwrap();
        let mut native = DirectoryFrame::open_on_device(&root, true, device).unwrap();
        assert!(matches!(native.reader, DirectoryReader::Bulk(_)));
        let after = string(&file);
        let old = directory_page_from_reader(&run, &root, Some(&after), 2, &mut portable).unwrap();
        let new = directory_page_from_reader(&run, &root, Some(&after), 2, &mut native).unwrap();
        assert!(new.has_more);
        assert_eq!(new.next_after_path, old.next_after_path);
        assert_eq!(
            serde_json::to_value(new.entries).unwrap(),
            serde_json::to_value(old.entries).unwrap()
        );
        assert!(new.issues.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn bundle_identifier_io_preserves_validation_and_rejects_symlink_plists() {
        let root = fixture();
        let app = root.join("Example.app");
        let info = app.join("Contents/Info.plist");
        fs::create_dir_all(info.parent().unwrap()).unwrap();
        let xml = |id| {
            format!(
                "<plist><dict><key>CFBundleIdentifier</key><string>{id}</string></dict></plist>"
            )
        };
        fs::write(&info, xml(" com.example.valid ")).unwrap();
        assert_eq!(bundle_id(&app).as_deref(), Some("com.example.valid"));
        fs::write(&info, xml("com.example..bad")).unwrap();
        assert_eq!(bundle_id(&app), None);
        fs::write(&info, xml("com.example.valid")).unwrap();
        let renamed = info.with_extension("original");
        fs::rename(&info, &renamed).unwrap();
        std::os::unix::fs::symlink(&renamed, &info).unwrap();
        assert_eq!(bundle_id(&app), None);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn bundle_identifier_uses_native_fallback_for_latin1_xml() {
        let root = fixture();
        let app = root.join("Latin-1.app");
        let plist = app.join("Contents/Info.plist");
        fs::create_dir_all(plist.parent().unwrap()).unwrap();
        fs::write(plist, plist::LATIN1_FIXTURE).unwrap();
        assert_eq!(bundle_id(&app).as_deref(), Some("com.example.latin"));
        fs::remove_dir_all(root).unwrap();
    }
    fn run_fixture(root: &Path) -> DiskScan {
        let run = fixture_run(root);
        scan_roots(run.clone(), vec![root.to_path_buf()]);
        let snapshot = run.snapshot.lock().unwrap().clone();
        snapshot
    }
    fn treemap_test_row(path: &str, bytes: u64, directory: bool) -> DiskEntry {
        let mut row = new_entry(Path::new(path), directory);
        row.allocated_bytes = bytes;
        row.complete = true;
        row
    }
    #[test]
    fn treemap_projection_is_largest_first_bounded_connected_and_physical() {
        let root = "/treemap-fixture".to_string();
        let base = vec![treemap_test_row(&root, 1_000_000, true)];
        let mut candidates = Vec::new();
        for n in 0..300 {
            candidates.push(treemap_test_row(&format!("{root}/d{n:03}"), n + 1, true));
        }
        candidates.extend([
            treemap_test_row(&format!("{root}/missing/leaf"), 900_000, true),
            treemap_test_row(&format!("{root}/chain"), 800_000, true),
            treemap_test_row(&format!("{root}/chain/second"), 700_000, true),
            treemap_test_row(&format!("{root}/chain/second/third"), 600_000, true),
            treemap_test_row(&format!("{root}/chain/second/third/fourth"), 500_000, true),
            treemap_test_row(&format!("{root}/zero"), 0, true),
        ]);
        let selected = treemap_extra_rows(std::slice::from_ref(&root), &base, candidates.iter());
        assert_eq!(selected.len(), MAX_TREEMAP_ROWS);
        assert!(selected.iter().map(entry_bytes).sum::<usize>() <= MAX_TREEMAP_BYTES);
        assert_eq!(selected[0].path, format!("{root}/chain"));
        assert!(selected.iter().any(|row| row.path.ends_with("/third")));
        assert!(!selected.iter().any(|row| row.path.contains("missing")
            || row.path.ends_with("fourth")
            || row.path.ends_with("zero")));
        assert!(selected.iter().any(|row| row.path.ends_with("/d299")));
        assert!(!selected.iter().any(|row| row.path.ends_with("/d000")));
        let expected: Vec<_> = selected.iter().map(|row| &row.path).collect();
        let reversed =
            treemap_extra_rows(std::slice::from_ref(&root), &base, candidates.iter().rev());
        assert_eq!(
            expected,
            reversed.iter().map(|row| &row.path).collect::<Vec<_>>()
        );
        let long_rows = (0..50)
            .map(|n| treemap_test_row(&format!("{root}/{n}-{}", "x".repeat(4096)), 1, true))
            .collect::<Vec<_>>();
        let limited = treemap_extra_rows(&[root], &base, long_rows.iter());
        assert!(limited.len() < long_rows.len());
        assert!(limited.iter().map(entry_bytes).sum::<usize>() <= MAX_TREEMAP_BYTES);
    }
    #[test]
    fn treemap_source_scope_cache_and_eviction_preserve_snapshot_accounting() {
        let root = fixture();
        let third = root.join("branch/second/third");
        fs::create_dir_all(third.join("fourth")).unwrap();
        fs::write(third.join("payload"), [4u8; 8192]).unwrap();
        let first = root.join("branch/second/a.bin");
        fs::write(&first, [8u8; 32768]).unwrap();
        fs::hard_link(&first, root.join("branch/second/z.bin")).unwrap();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let source = run.snapshot.lock().unwrap().clone();
        assert!(source
            .treemap_entries
            .iter()
            .any(|row| row.path == string(&third)));
        assert!(!source
            .treemap_entries
            .iter()
            .any(|row| row.path.ends_with("fourth")));
        let source_entries = serde_json::to_value(&source.entries).unwrap();
        let view = snapshot_view(&run, &string(&root.join("branch"))).unwrap();
        let linked: Vec<_> = view
            .treemap_entries
            .iter()
            .filter(|row| row.path.ends_with("a.bin") || row.path.ends_with("z.bin"))
            .collect();
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].path, string(&first));
        assert_eq!(
            linked[0].allocated_bytes,
            allocated(&fs::metadata(&first).unwrap())
        );
        let cache = serde_json::to_value(cache_value("treemap-fixture", &run)).unwrap();
        assert!(cache["snapshot"].get("treemapEntries").is_none());
        let restored = run_from_cache(serde_json::from_value(cache.clone()).unwrap(), true);
        fs::remove_dir_all(&root).unwrap();
        let restored_source = restored.snapshot.lock().unwrap().clone();
        assert_eq!(
            serde_json::to_value(&restored_source.entries).unwrap(),
            source_entries
        );
        assert_eq!(restored_source.allocated_bytes, source.allocated_bytes);
        assert_eq!(
            serde_json::to_value(&restored_source.treemap_entries).unwrap(),
            serde_json::to_value(&source.treemap_entries).unwrap()
        );
        let restored_view = snapshot_view(&restored, &string(&root.join("branch"))).unwrap();
        assert_eq!(restored_view.allocated_bytes, view.allocated_bytes);
        assert_eq!(
            serde_json::to_value(restored_view.treemap_entries).unwrap(),
            serde_json::to_value(view.treemap_entries).unwrap()
        );
        let mut evicted: Cache = serde_json::from_value(cache).unwrap();
        // A stale derived field is ignored when the underlying detail was evicted.
        evicted.snapshot.treemap_entries = source.treemap_entries;
        evicted.index.clear();
        evicted.file_details = FileDetails::default();
        let evicted = run_from_cache(evicted, true);
        assert!(evicted.snapshot.lock().unwrap().treemap_entries.is_empty());
    }
    #[test]
    fn treemap_extra_rows_require_terminal_source_and_preserve_partial_flags() {
        let root = Path::new("/treemap-fixture");
        let run = fixture_run(root);
        let mut snapshot = run.snapshot.lock().unwrap().clone();
        let row = treemap_test_row("/treemap-fixture/child", 100, true);
        let index = HashMap::from([(row.path.clone(), row)]);
        for (status, freshness) in [
            ("running", "updating"),
            ("cancelled", "partial"),
            ("failed", "partial"),
        ] {
            snapshot.status = status.into();
            snapshot.freshness = freshness.into();
            assert!(treemap_projection(&snapshot, &index, &[]).is_empty());
        }
        assert!(serde_json::to_value(&snapshot)
            .unwrap()
            .get("treemapEntries")
            .is_none());
        snapshot.status = "complete".into();
        snapshot.freshness = "partial".into();
        assert_eq!(treemap_projection(&snapshot, &index, &[]).len(), 1);
        let mut partial_index = index;
        partial_index.values_mut().next().unwrap().complete = false;
        assert!(!treemap_projection(&snapshot, &partial_index, &[])[0].complete);
    }
    #[test]
    fn basic_scope_policy_is_lexical_and_covers_data_aliases_and_other_users() {
        let home = Path::new("/Users/tester");
        for path in [
            "/Users/tester/Documents/never-open",
            "/Users/tester/Desktop",
            "/Users/tester/downloads",
            "/Users/tester/Library/Mail",
            "/Users/tester/Pictures",
            "/Users/tester/Music",
            "/Users/tester/Movies",
            "/Users/another/.codex",
            "/System/Volumes/Data/Users/tester/Documents",
            "/system/volumes/data/users/TESTER/LIBRARY/Containers",
            "/System/Volumes/Data/Library",
            "/Volumes/External",
            "/Library/Application Support",
            "/somewhere/archive.photoslibrary",
            "/private/var/db",
        ] {
            assert!(protected_path_with_home(Path::new(path), home), "{path}");
        }
        for path in [
            "/Applications",
            "/Users/tester",
            "/Users/tester/.codex",
            "/Users/tester/projects",
            "/System/Volumes/Data/Applications",
        ] {
            assert!(!protected_path_with_home(Path::new(path), home), "{path}");
        }
    }
    #[test]
    fn borrowed_child_policy_matches_full_lexical_protection() {
        use std::ffi::OsStr;
        for home in ["/Users/TestKr", "/Users", "/opt/user", "/"] {
            let home = Path::new(home);
            for parent in [
                "/",
                "/Users",
                "/Users/TestKr",
                "/Users/TestKr/project",
                "/opt/user",
                "/System/Volumes/Data",
                "/System/Volumes/Data/Users/TestKr",
            ] {
                let parent = Path::new(parent);
                if protected_path_with_home(parent, home) {
                    continue;
                }
                let rules = ChildRules::new(parent, false, Some(home));
                for name in [
                    "library",
                    "TESTKR",
                    "TestKr",
                    "Private",
                    "DOCUMENTS",
                    "projects",
                    "ordinary",
                    "Albums.PHOTOLIBRARY",
                    "Albüm.photoslibrary",
                    ".trash",
                ] {
                    let name = OsStr::new(name);
                    let fallback = || protected_path_with_home(&parent.join(name), home);
                    assert_eq!(
                        rules.denies(name, fallback),
                        fallback(),
                        "{parent:?}/{name:?} ({home:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn idle_workers_take_shallow_jobs_without_changing_exact_recursive_rows() {
        let root = fixture();
        let roots = [root.clone()];
        let big = root.join("nested/a");
        fs::create_dir_all(&big).unwrap();
        let owner = big.join("payload");
        fs::write(&owner, [3u8; 8192]).unwrap();
        for n in 0..32 {
            let branch = root.join(format!("nested/branch-{n}/leaf"));
            fs::create_dir_all(&branch).unwrap();
            fs::write(branch.join("data"), [1u8; 512]).unwrap();
            fs::hard_link(&owner, branch.join("alias")).unwrap();
        }
        let excluded = root.join("nested/Library/CloudStorage");
        fs::create_dir_all(&excluded).unwrap();
        fs::write(excluded.join("never-measured"), [5u8; 32768]).unwrap();
        let serial = fixture_run(&root);
        scan_roots_with_workers(serial.clone(), roots.to_vec(), 1);
        let parallel = fixture_run(&root);
        let seen = Mutex::new(HardlinkOwners::new());
        let queue = ScanQueue::new(1, ScanBudget::fixture(1, 4, 48));
        std::thread::scope(|scope| {
            let producer = RootProducer(&queue);
            for _ in 0..4 {
                scope.spawn(|| scan_queue(&parallel, &roots, &seen, &queue));
            }
            let timeout = Instant::now() + Duration::from_secs(5);
            while queue.idle.load(Ordering::Relaxed) < 4 {
                assert!(
                    Instant::now() < timeout,
                    "workers did not wait on the queue"
                );
                std::thread::yield_now();
            }
            queue_root(
                &parallel,
                &root,
                &seen,
                0,
                Some(&queue.descriptors),
                |job| queue.submit_root(&parallel, job, false),
            );
            drop(producer);
        });
        assert!(
            queue.shares.load(Ordering::Relaxed) > 0,
            "fixture did not share a subtree"
        );
        normalize_hardlink_ownership(&parallel, &seen, &roots);
        let counters = |run: &Run| {
            let s = run.snapshot.lock().unwrap();
            (
                s.allocated_bytes,
                s.logical_bytes,
                s.scanned_files,
                s.scanned_directories,
                s.issue_count,
            )
        };
        let expected = counters(&serial);
        assert_eq!(expected.1, 16384 + 8192 + 32 * 512);
        assert_eq!(expected.2, 2 + 2 * 32);
        assert_eq!(expected.4, 1);
        assert_eq!(counters(&parallel), expected);
        let serial_index = serial.index.lock().unwrap();
        let parallel_index = parallel.index.lock().unwrap();
        assert_eq!(serial_index.len(), parallel_index.len());
        for (path, row) in serial_index
            .iter()
            .filter(|(name, _)| *name != &string(&root))
        {
            let other = &parallel_index[path];
            assert_eq!(
                (
                    row.allocated_bytes,
                    row.logical_bytes,
                    row.file_count,
                    row.directory_count,
                    row.complete
                ),
                (
                    other.allocated_bytes,
                    other.logical_bytes,
                    other.file_count,
                    other.directory_count,
                    other.complete
                ),
                "{path}"
            );
        }
        let row = &parallel_index[&string(&root.join("nested"))];
        assert!(!row.complete);
        assert_eq!(row.logical_bytes, expected.1);
        assert_eq!(row.file_count, expected.2);
        drop(parallel_index);
        drop(serial_index);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn deep_steal_preserves_exact_traversal_when_anchor_budget_is_exhausted() {
        let root = fixture();
        let roots = [root.clone()];
        const BRANCHES: usize = 16;
        const WORKERS: usize = 4;
        for branch in 0..BRANCHES {
            let mut leaf = root.join(format!("nested/branch-{branch}"));
            for _ in 2..MAX_DIRECTORY_HANDLES {
                leaf.push("d");
            }
            fs::create_dir_all(&leaf).unwrap();
            fs::write(leaf.join("payload"), [1u8; 1024]).unwrap();
        }
        let counters = |run: &Run| {
            let s = run.snapshot.lock().unwrap();
            (
                s.scanned_files,
                s.scanned_directories,
                s.logical_bytes,
                s.allocated_bytes,
                s.issue_count,
            )
        };
        let mut limited = None;
        for split_slots in [0, 1] {
            let run = fixture_run(&root);
            let seen = Mutex::new(HardlinkOwners::new());
            let queue = ScanQueue::new(1, ScanBudget::fixture(1, WORKERS, split_slots));
            std::thread::scope(|scope| {
                let _producer = RootProducer(&queue);
                for _ in 0..queue.descriptors.workers() {
                    scope.spawn(|| scan_queue(&run, &roots, &seen, &queue));
                }
                let deadline = Instant::now() + Duration::from_secs(5);
                while queue.idle.load(Ordering::Relaxed) < WORKERS {
                    assert!(
                        Instant::now() < deadline,
                        "workers did not wait on the queue"
                    );
                    std::thread::yield_now();
                }
                queue_root(&run, &root, &seen, 0, Some(&queue.descriptors), |job| {
                    queue.submit_root(&run, job, false)
                });
            });
            let (open, peak, limit, denied) = queue.descriptors.usage();
            assert_eq!(open, 0, "a cursor or pinned directory leaked");
            assert!(
                (MAX_DIRECTORY_HANDLES + 1..=limit).contains(&peak),
                "FD peak {peak} exceeds limit {limit} or did not exercise full depth"
            );
            let counts = counters(&run);
            let branch_files = BRANCHES as u64;
            assert_eq!(counts.0, 1 + branch_files);
            assert_eq!(
                counts.1,
                3 + branch_files * (MAX_DIRECTORY_HANDLES as u64 - 1)
            );
            assert_eq!(counts.2, 16384 + branch_files * 1024);
            assert_eq!(counts.4, 0);
            let index = run.index.lock().unwrap();
            let parent = &index[&string(&root.join("nested"))];
            assert!(parent.complete);
            assert_eq!(
                (
                    parent.file_count,
                    parent.directory_count,
                    parent.logical_bytes
                ),
                (counts.0, counts.1 - 1, counts.2)
            );
            let shares = queue.shares.load(Ordering::Relaxed);
            if split_slots == 0 {
                assert_eq!(shares, 0);
                assert!(denied > 0, "fixture did not take the local DFS fallback");
                limited = Some(counts);
            } else {
                assert!(shares > 0, "fixture did not steal a subtree");
                assert_eq!(Some(counts), limited);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn one_producer_reservation_drains_prior_root_before_reusing_slots() {
        let roots = [fixture(), fixture()];
        let budget = ScanBudget::fixture(1, 1, 0);
        for root in &roots {
            let mut leaf = root.join("nested/child");
            for _ in 2..MAX_DIRECTORY_HANDLES {
                leaf.push("d");
            }
            fs::create_dir_all(&leaf).unwrap();
            fs::write(leaf.join("deep"), [1u8; 1024]).unwrap();
        }
        let run = fixture_run(&roots[0]);
        let seen = Mutex::new(HardlinkOwners::new());
        traverse_roots(&run, &roots, &seen, budget.clone());
        let (open, peak, limit, _) = budget.usage();
        assert_eq!(open, 0);
        assert!((MAX_DIRECTORY_HANDLES + 1..=limit).contains(&peak));
        let snapshot = run.snapshot.lock().unwrap();
        assert_eq!(snapshot.issue_count, 0);
        assert_eq!(snapshot.logical_bytes, 2 * (16384 + 1024));
        assert_eq!(snapshot.scanned_files, 4);
        assert_eq!(
            snapshot.scanned_directories,
            2 * (MAX_DIRECTORY_HANDLES as u64 + 1)
        );
        for root in roots {
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn unretained_split_directory_still_merges_into_its_published_ancestor() {
        let root = PathBuf::from("/fixture");
        let top = root.join("top");
        let deep = top.join("child/deep");
        let mut p = Progress {
            root,
            ..Progress::default()
        };
        let ancestor = Arc::new(SplitParent::new(None));
        let branch = Arc::new(SplitParent::new(Some(ancestor.clone())));
        ancestor.reserve();
        branch.reserve();
        assert!(ancestor
            .close(ClosedDirectory {
                path: top.clone(),
                totals: Totals {
                    allocated: 8,
                    logical: 1,
                    files: 1,
                    directories: 1,
                    complete: true,
                },
                retained: true,
            })
            .is_none());
        assert!(branch
            .close(ClosedDirectory {
                path: deep.clone(),
                totals: Totals {
                    allocated: 16,
                    logical: 3,
                    files: 2,
                    directories: 2,
                    complete: true,
                },
                retained: false,
            })
            .is_none());
        assert!(p.completed.is_empty());
        propagate_split(
            Some(branch),
            Totals {
                allocated: 32,
                logical: 5,
                files: 3,
                directories: 1,
                complete: false,
            },
            &mut p,
        );
        assert!(!p.rows.contains_key(&deep));
        assert_eq!(p.rows.len(), 1);
        assert_eq!(p.completed.len(), 1);
        for row in [&p.rows[&top], &p.completed[&string(&top)]] {
            assert_eq!(
                (
                    row.allocated_bytes,
                    row.logical_bytes,
                    row.file_count,
                    row.directory_count,
                    row.complete,
                ),
                (56, 9, 6, 4, false)
            );
        }
    }

    #[test]
    fn cancelled_shared_job_releases_closed_parent_without_double_counting() {
        let root = fixture();
        let run = fixture_run(&root);
        let seen = Mutex::new(HardlinkOwners::new());
        let mut jobs = Vec::new();
        queue_root(&run, &root, &seen, 0, None, |job| {
            jobs.push(job);
            true
        });
        let mut job = jobs.pop().unwrap();
        let parent = Arc::new(SplitParent::new(None));
        let aggregator_path = root.join("aggregator");
        parent.reserve();
        assert!(parent
            .close(ClosedDirectory {
                path: aggregator_path.clone(),
                totals: Totals {
                    allocated: 32,
                    logical: 20,
                    files: 1,
                    directories: 1,
                    complete: true,
                },
                retained: true,
            })
            .is_none());
        job.split_parent = Some(parent);
        run.cancelled.store(true, Ordering::Relaxed);
        scan_queued_subtree(&run, &job, &root, &seen, true);
        let index = run.index.lock().unwrap();
        let row = &index[&string(&aggregator_path)];
        assert!(!row.complete);
        assert_eq!(
            (
                row.allocated_bytes,
                row.logical_bytes,
                row.file_count,
                row.directory_count
            ),
            (32, 20, 1, 1)
        );
        assert!(!index.contains_key(&string(&job.path)));
        drop(index);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn protected_selected_root_is_rejected_before_existence_or_metadata_checks() {
        let candidate = home()
            .unwrap()
            .join("Documents/nonexistent-permission-fixture");
        let error = start_disk_scan(Some(string(&candidate)), false).unwrap_err();
        assert!(error.starts_with("permission-required:"), "{error}");
        let traversal = home()
            .unwrap()
            .join(".codex/../Documents/nonexistent-permission-fixture");
        assert!(
            validated_roots_with_options(Some(string(&traversal)), false)
                .unwrap_err()
                .contains("parent traversal")
        );
    }
    #[test]
    fn full_and_basic_inventory_caches_have_distinct_keys() {
        let roots = vec![PathBuf::from("/Applications")];
        assert_ne!(cache_key(&roots, false), cache_key(&roots, true));
    }
    #[test]
    fn basic_traversal_excludes_protected_children_with_partial_coverage() {
        // Owned temporary fixture only: never access real protected user data.
        let root = home().unwrap().join(format!(
            ".macdisk-permission-fixture-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("public-fixture"), [1u8; 4096]).unwrap();
        let private = root.join("archive.photoslibrary");
        fs::create_dir(&private).unwrap();
        fs::write(private.join("must-not-inventory"), [7u8; 16384]).unwrap();
        let mut run = fixture_run(&root);
        Arc::get_mut(&mut run).unwrap().allow_protected = false;
        scan_roots(run.clone(), vec![root.clone()]);
        let snapshot = run.snapshot.lock().unwrap();
        assert_eq!(snapshot.status, "complete");
        assert!(!snapshot.coverage_complete);
        assert_eq!(
            snapshot.freshness, "verified",
            "Intentional privacy exclusions are a known scope policy"
        );
        assert_eq!(snapshot.scanned_files, 1);
        assert!(snapshot
            .issues
            .iter()
            .any(|i| i.path == string(&private) && i.kind == "permission-excluded"));
        assert!(!snapshot
            .entries
            .iter()
            .any(|e| e.path.starts_with(&string(&private))));
        drop(snapshot);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn bulk_metadata_matches_stat_and_portable_traversal() {
        let root = fixture();
        let child = root.join("nested/child/data");
        let mut directory = bulk::BulkDirectory::open(child.parent().unwrap(), None).unwrap();
        let node = directory.next(child.parent().unwrap()).unwrap().unwrap();
        let native = node
            .metadata
            .expect("APFS should return requested batch metadata");
        let portable = InventoryMeta::read(&child).unwrap();
        assert_eq!(
            (
                native.allocated,
                native.logical,
                native.device,
                native.inode,
                native.links
            ),
            (
                portable.allocated,
                portable.logical,
                portable.device,
                portable.inode,
                portable.links
            )
        );
        let native_run = fixture_run(&root);
        let portable_run = fixture_run(&root);
        scan_job(
            &native_run,
            &root,
            &root,
            &Mutex::new(HardlinkOwners::new()),
            true,
        );
        scan_job(
            &portable_run,
            &root,
            &root,
            &Mutex::new(HardlinkOwners::new()),
            false,
        );
        let a = native_run.snapshot.lock().unwrap();
        let b = portable_run.snapshot.lock().unwrap();
        assert_eq!(
            (
                a.allocated_bytes,
                a.logical_bytes,
                a.scanned_files,
                a.scanned_directories,
                a.issue_count
            ),
            (
                b.allocated_bytes,
                b.logical_bytes,
                b.scanned_files,
                b.scanned_directories,
                b.issue_count
            )
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[ignore = "focused owned-fixture performance benchmark"]
    #[cfg(target_os = "macos")]
    fn benchmark_bulk_against_portable_owned_fixture() {
        let root = fixture();
        for directory in 0..32 {
            let path = root.join(format!("batch-{directory}"));
            fs::create_dir(&path).unwrap();
            for file in 0..400 {
                fs::write(path.join(format!("entry-{file}")), [1u8; 16]).unwrap();
            }
        }
        let fork_file = root.join("resource");
        fs::write(&fork_file, [1u8; 4096]).unwrap();
        fs::write(fork_file.join("..namedfork/rsrc"), [2u8; 8192]).unwrap();
        let sparse = fs::File::create(root.join("sparse")).unwrap();
        sparse.set_len(64 * 1024 * 1024).unwrap();
        let native_run = fixture_run(&root);
        let portable_run = fixture_run(&root);
        let started = Instant::now();
        scan_job(
            &native_run,
            &root,
            &root,
            &Mutex::new(HardlinkOwners::new()),
            true,
        );
        let native_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        scan_job(
            &portable_run,
            &root,
            &root,
            &Mutex::new(HardlinkOwners::new()),
            false,
        );
        let portable_ms = started.elapsed().as_secs_f64() * 1000.0;
        let a = native_run.snapshot.lock().unwrap();
        let b = portable_run.snapshot.lock().unwrap();
        assert_eq!(
            (
                a.allocated_bytes,
                a.logical_bytes,
                a.scanned_files,
                a.scanned_directories,
                a.issue_count
            ),
            (
                b.allocated_bytes,
                b.logical_bytes,
                b.scanned_files,
                b.scanned_directories,
                b.issue_count
            )
        );
        let result = serde_json::json!({
            "nativeMs": native_ms,
            "portableMs": portable_ms,
            "speedup": portable_ms / native_ms,
            "files": a.scanned_files,
            "directories": a.scanned_directories,
            "allocatedBytes": a.allocated_bytes,
            "logicalBytes": a.logical_bytes,
            "issueCount": a.issue_count,
            "includesSparseAndResourceFork": true,
            "metadataBatchBytes": BULK_BUFFER_BYTES / 8 * 8,
        });
        println!("{result}");
        if let Ok(path) = std::env::var("MACDISK_FIXTURE_BENCH_OUTPUT") {
            fs::write(path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn native_and_portable_directory_open_reject_symlinks() {
        use std::os::unix::fs::symlink;
        let root = fixture();
        let link = root.join("link");
        symlink(root.join("nested"), &link).unwrap();
        assert!(DirectoryFrame::open(&link, true).is_err());
        assert!(DirectoryFrame::open(&link, false).is_err());
        assert!(DirectoryFrame::open(&link.join("child"), true).is_err());
        assert!(DirectoryFrame::open(&link.join("child"), false).is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn application_bundle_appears_before_whole_scan_finishes() {
        let root = fixture();
        let app = root.join("Applications/Nested/Demo.app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("demo"), [1u8; 4096]).unwrap();
        let run = fixture_run(&root);
        let mut p = Progress {
            root: root.clone(),
            user_applications: Some(root.join("Applications")),
            row_bytes: MAX_SHALLOW_BYTES,
            ..Progress::default()
        };
        emit_directory(
            ClosedDirectory {
                path: app.join("Contents/Helpers/Worker.app"),
                totals: Totals {
                    allocated: 1024,
                    ..Totals::default()
                },
                retained: false,
            },
            &mut p,
        );
        assert!(p.rows.is_empty());
        assert!(p.completed.is_empty());
        assert!(p.app_candidates.is_empty());
        emit_directory(
            ClosedDirectory {
                path: app.clone(),
                totals: Totals {
                    allocated: 4096,
                    ..Totals::default()
                },
                retained: false,
            },
            &mut p,
        );
        flush(&run, &mut p);
        {
            let snapshot = run.snapshot.lock().unwrap();
            assert_eq!(snapshot.status, "running");
            assert_eq!(snapshot.applications[0].bundle_bytes, 4096);
            assert!(snapshot.entries.is_empty());
        }
        assert_eq!(application_attribution(&run)[0].path, string(&app));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cancelled_scan_never_claims_complete_coverage() {
        let root = fixture();
        let run = fixture_run(&root);
        run.cancelled.store(true, Ordering::Relaxed);
        scan_roots(run.clone(), vec![root.clone()]);
        let s = run.snapshot.lock().unwrap();
        assert_eq!(s.status, "cancelled");
        assert!(!s.coverage_complete);
        assert_eq!(s.scanned_files, 0);
        assert!(s.entries.iter().all(|e| !e.complete));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn permission_gap_is_visible_and_does_not_abort_other_jobs() {
        use std::os::unix::fs::PermissionsExt;
        let root = fixture();
        let denied = root.join("denied");
        fs::create_dir(&denied).unwrap();
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
        let s = run_fixture(&root);
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(s.status, "complete");
        assert!(!s.coverage_complete);
        assert_eq!(s.freshness, "partial");
        assert!(s.issue_count > 0);
        assert_eq!(s.scanned_files, 1);
        assert!(s.issues.iter().any(|i| i.kind == "unreadable"));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn unreadable_refresh_keeps_the_complete_cache_history_and_durable_generation() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let saved = registry().lock().unwrap().active.clone();
        let key = cache_key(std::slice::from_ref(&root), true);
        let good = fixture_run(&root);
        let good_id = unique_id(&good, "before-read-gap");
        registry().lock().unwrap().active = Some(good_id.clone());
        scan_with_incremental(good.clone(), vec![root.clone()], 2, &key, false);
        write_cache(&key, &good, false);
        let cache_path = cache_file(&key).unwrap();
        let db_path = cache_path.with_extension("index.sqlite");
        let complete_bytes = fs::read(&cache_path).unwrap();
        let index_bytes = fs::read(&db_path).unwrap();
        let history_before = history::records(&key, INDEX_POLICY_VERSION)
            .into_iter()
            .map(|r| r.summary.id)
            .collect::<Vec<_>>();
        fs::set_permissions(root.join("nested"), fs::Permissions::from_mode(0o000)).unwrap();
        let failed = fixture_run(&root);
        let failed_id = unique_id(&failed, "after-read-gap");
        registry().lock().unwrap().active = Some(failed_id);
        scan_with_incremental(failed.clone(), vec![root.clone()], 2, &key, false);
        fs::set_permissions(root.join("nested"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(failed.snapshot.lock().unwrap().freshness, "partial");
        finish_run(&key, &failed);
        assert_eq!(fs::read(&cache_path).unwrap(), complete_bytes);
        assert_eq!(fs::read(&db_path).unwrap(), index_bytes);
        assert_eq!(read_cache(&key).unwrap().snapshot.scan_id, good_id);
        assert_eq!(
            history::records(&key, INDEX_POLICY_VERSION)
                .into_iter()
                .map(|r| r.summary.id)
                .collect::<Vec<_>>(),
            history_before
        );
        assert_eq!(
            read_cache_at(&checkpoint_file(&key).unwrap(), &key, true)
                .unwrap()
                .snapshot
                .freshness,
            "partial"
        );
        fs::remove_file(db_path).unwrap();
        history_fixture_cleanup(&root, saved);
    }
    #[test]
    fn measurement_gap_is_retained_after_issue_detail_limit_without_an_index_recorder() {
        let root = fixture();
        let run = fixture_run(&root);
        for _ in 0..MAX_ISSUES + 1 {
            issue(
                &mut run.snapshot.lock().unwrap(),
                &root,
                "cloud-excluded",
                "Known scope exclusion".into(),
            );
        }
        record_exclusion(
            &run,
            &root.join("late-error"),
            "unreadable",
            "Metadata disappeared",
        );
        scan_roots(run.clone(), vec![root.clone()]);
        assert_eq!(run.snapshot.lock().unwrap().issues.len(), MAX_ISSUES);
        assert_eq!(run.snapshot.lock().unwrap().freshness, "partial");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn complete_file_rejects_explicit_partial_freshness_but_accepts_legacy_absence() {
        let root = fixture();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let key = cache_key(std::slice::from_ref(&root), true);
        let mut value = serde_json::to_value(cache_value(&key, &run)).unwrap();
        let path = root.join("freshness-cache.json");
        for freshness in ["partial", "updating"] {
            value["snapshot"]["freshness"] = freshness.into();
            fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(read_cache_at(&path, &key, false).is_none());
        }
        value["snapshot"]
            .as_object_mut()
            .unwrap()
            .remove("freshness");
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(read_cache_at(&path, &key, false).is_some());
        fs::remove_dir_all(root).unwrap();
    }
    fn comparison_fixture(rows: &[(&str, u64, u64, bool)]) -> Cache {
        let run = fixture_run(Path::new("/comparison-fixture"));
        run.snapshot.lock().unwrap().status = "complete".into();
        run.snapshot.lock().unwrap().freshness = "verified".into();
        let mut cache = cache_value("comparison", &run);
        for (path, bytes, directories, complete) in rows {
            let mut row = new_entry(Path::new(path), true);
            row.allocated_bytes = *bytes;
            row.directory_count = *directories;
            row.complete = *complete;
            cache.index.insert(path.to_string(), row);
        }
        cache
    }
    fn compare_fixture(before: &Cache, after: &Cache, scope: Option<&Path>) -> DiskScanComparison {
        let mut result = DiskScanComparison {
            status: String::new(),
            refreshing: false,
            baseline_id: None,
            current_id: None,
            baseline_started_at_ms: None,
            baseline_updated_at_ms: None,
            current_started_at_ms: 0,
            current_updated_at_ms: 0,
            roots: after.snapshot.roots.clone(),
            entries: vec![],
            growth_leaders: vec![],
            growth_bytes: 0,
            reduction_bytes: 0,
            net_bytes: 0,
            limited: false,
        };
        compare_archives(before, after, scope, &mut result);
        result
    }
    #[test]
    fn comparison_propagates_absence_through_new_and_deleted_deep_directories() {
        let empty = comparison_fixture(&[("/comparison-fixture", 0, 1, true)]);
        let deep = comparison_fixture(&[
            ("/comparison-fixture", 80, 4, true),
            ("/comparison-fixture/a", 80, 3, true),
            ("/comparison-fixture/a/b", 80, 2, true),
            ("/comparison-fixture/a/b/c", 80, 1, true),
        ]);
        for (before, after, growth, reduction) in [(&empty, &deep, 80, 0), (&deep, &empty, 0, 80)] {
            let result = compare_fixture(before, after, Some(Path::new("/comparison-fixture/a/b")));
            assert_eq!(
                (result.growth_bytes, result.reduction_bytes),
                (growth, reduction)
            );
            assert_eq!(result.entries.len(), 1);
            assert_eq!(result.entries[0].path, "/comparison-fixture/a/b/c");
        }
        // A retained descendant cannot bridge an omitted intermediate directory.
        let mut gap = deep.clone();
        gap.index.remove("/comparison-fixture/a/b");
        let result = compare_fixture(&empty, &gap, None);
        assert!(!result.entries.iter().any(|row| row.path.ends_with("/c")));
        let mut unreadable = empty;
        unreadable
            .index
            .get_mut("/comparison-fixture")
            .unwrap()
            .complete = false;
        assert_eq!(
            compare_fixture(&unreadable, &deep, None).status,
            "unavailable"
        );
    }

    #[test]
    fn historical_small_files_survive_top_sample_displacement_restart_and_net_reduction() {
        let root = fixture();
        for index in 0..120 {
            fs::write(root.join(format!("large-{index}")), vec![7; 65_536]).unwrap();
        }
        let before_run = fixture_run(&root);
        scan_roots(before_run.clone(), vec![root.clone()]);
        let before = cache_value("fixture", &before_run);
        fs::create_dir_all(root.join("new/a/b")).unwrap();
        let direct = root.join("tiny");
        let deep = root.join("new/a/b/tiny");
        fs::write(&direct, vec![1; 4096]).unwrap();
        fs::write(&deep, vec![2; 4096]).unwrap();
        for index in 0..3 {
            fs::remove_file(root.join(format!("large-{index}"))).unwrap();
        }
        let after_run = fixture_run(&root);
        scan_roots(after_run.clone(), vec![root.clone()]);
        let after = cache_value("fixture", &after_run);
        assert!(!after
            .snapshot
            .entries
            .iter()
            .any(|row| row.path == string(&direct)));
        // Exercise the durable format and cache->Run cloning, with the source
        // filesystem gone: historical comparison must never read it again.
        let before =
            decode_cache_bytes(&bounded_cache_bytes(&before, MAX_CACHE_FILE_BYTES).unwrap())
                .unwrap();
        let after = decode_cache_bytes(&bounded_cache_bytes(&after, MAX_CACHE_FILE_BYTES).unwrap())
            .unwrap();
        let restored = run_from_cache(after.clone(), true);
        assert_eq!(
            restored.file_details.lock().unwrap().rows.len(),
            after.file_details.rows.len()
        );
        let expected_direct = allocated(&fs::symlink_metadata(&direct).unwrap());
        let expected_deep = allocated(&fs::symlink_metadata(&deep).unwrap());
        fs::remove_dir_all(&root).unwrap();
        let result = compare_fixture(&before, &after, None);
        for (path, expected) in [(direct, expected_direct), (deep.clone(), expected_deep)] {
            let row = result
                .entries
                .iter()
                .find(|row| row.path == string(&path))
                .unwrap();
            assert_eq!(
                (row.kind.as_str(), row.before_bytes, row.after_bytes),
                ("file", 0, expected)
            );
        }
        assert!(result
            .entries
            .iter()
            .any(|row| row.path.ends_with("/large-0") && row.reduction_bytes > 0));
        assert!(result.growth_bytes >= expected_direct + expected_deep);
        assert!(result.reduction_bytes > result.growth_bytes);
        assert!(result.net_bytes < 0);
        let scoped = compare_fixture(&before, &after, deep.parent());
        assert_eq!(
            scoped
                .entries
                .iter()
                .find(|row| row.kind == "file")
                .unwrap()
                .path,
            string(&deep)
        );
    }

    #[test]
    fn historical_missing_samples_and_detail_budget_never_imply_zero() {
        let root = fixture();
        let old = root.join("nested/child/data");
        let before_run = fixture_run(&root);
        scan_roots(before_run.clone(), vec![root.clone()]);
        let mut before = cache_value("fixture", &before_run);
        fs::write(root.join("nested/child/new"), vec![1; 8192]).unwrap();
        fs::remove_file(&old).unwrap();
        let after_run = fixture_run(&root);
        scan_roots(after_run.clone(), vec![root.clone()]);
        let after = cache_value("fixture", &after_run);
        // Old archives have no file_details; their missing top sample is not
        // evidence that the now-visible file was absent.
        let mut legacy = serde_json::to_value(&before).unwrap();
        legacy.as_object_mut().unwrap().remove("file_details");
        before = serde_json::from_value(legacy).unwrap();
        before.snapshot.entries.retain(|row| row.kind != "file");
        let result = compare_fixture(&before, &after, None);
        assert_eq!(result.status, "ready");
        assert!(result.limited);
        assert!(!result.entries.iter().any(|row| row.kind == "file"));
        // Publication pressure discards optional detail before directories.
        let mut pressured = after.clone();
        assert!(!pressured.file_details.rows.is_empty());
        pressured.file_details.bytes = 0;
        let mut without_detail = Cache {
            file_details: FileDetails::default(),
            ..after.clone()
        };
        let compact_size = bounded_cache_bytes(&without_detail, MAX_CACHE_FILE_BYTES)
            .unwrap()
            .len();
        let projected_size = cache_bytes(&mut without_detail, MAX_CACHE_FILE_BYTES)
            .unwrap()
            .len();
        // An empty projection can be smaller than the compact header, which
        // identifies the missing projection separately from the index seal.
        let limit = compact_size.min(projected_size) as u64;
        let original_directories = pressured.index.len();
        let bytes = cache_bytes(&mut pressured, limit).unwrap();
        assert_eq!(bytes.len() as u64, limit);
        assert!(pressured.file_details.rows.is_empty());
        assert_eq!(pressured.index.len(), original_directories);
        assert_eq!(pressured.index_complete, after.index_complete);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn historical_file_directory_replacement_preserves_descendants_and_conservation() {
        let root = fixture();
        let target = root.join("replacement");
        fs::write(&target, vec![1; 65_536]).unwrap();
        let old = fixture_run(&root);
        scan_roots(old.clone(), vec![root.clone()]);
        let before = cache_value("fixture", &old);
        fs::remove_file(&target).unwrap();
        fs::create_dir_all(target.join("deep")).unwrap();
        let child = target.join("deep/tiny");
        fs::write(&child, vec![2; 8192]).unwrap();
        let new = fixture_run(&root);
        scan_roots(new.clone(), vec![root.clone()]);
        let after = cache_value("fixture", &new);
        for (a, b) in [(&before, &after), (&after, &before)] {
            let result = compare_fixture(a, b, None);
            assert!(result
                .entries
                .iter()
                .any(|row| row.path == string(&child) && row.kind == "file"));
            assert!(result
                .entries
                .iter()
                .any(|row| row.path == string(&target) && row.kind == "directory"));
            assert_eq!(
                result.net_bytes,
                comparison_net(a.snapshot.allocated_bytes, b.snapshot.allocated_bytes)
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn historical_file_detail_allowance_is_bounded_and_independent() {
        let mut details = FileDetails::default();
        for index in 0..40_000 {
            details.retain(Path::new(&format!("/detail-budget/{index}")), 1, 1, 64);
        }
        assert!(details.rows.len() < 25_000);
        assert!(details.bytes <= 4 * MIB as usize);
        let rows = details.rows.len();
        details.retain(Path::new("/detail-budget/after-exhaustion"), 1, 1, 64);
        assert_eq!(details.rows.len(), rows);
        let root = fixture();
        let run = fixture_run(&root);
        run.file_details.lock().unwrap().bytes = 16 * MIB as usize;
        scan_roots(run.clone(), vec![root.clone()]);
        assert!(run.file_details.lock().unwrap().rows.is_empty());
        assert!(run.file_details_full.load(Ordering::Relaxed));
        // Once full, traversal does not allocate pending paths or take the
        // detail lock again, even while another operation owns that lock.
        let held = run.file_details.lock().unwrap();
        let mut pending = Progress::default();
        for index in 0..1000 {
            record_file_detail(
                &run,
                &mut pending,
                Path::new(&format!("/after-full/{index}")),
                1,
                1,
            );
        }
        assert!(pending.file_details.is_empty());
        assert_eq!(pending.file_detail_bytes, 0);
        drop(held);
        assert!(run.index_complete.load(Ordering::Relaxed));
        assert!(run
            .index
            .lock()
            .unwrap()
            .contains_key(&string(&root.join("nested/child"))));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn historical_file_details_normalize_all_hardlink_names() {
        let root = fixture();
        let canonical = root.join("a-link");
        let first = root.join("z-link");
        fs::write(&first, vec![1; 8192]).unwrap();
        fs::hard_link(&first, &canonical).unwrap();
        let run = fixture_run(&root);
        let owners = Mutex::new(HardlinkOwners::new());
        let mut progress = Progress::default();
        for path in [&first, &canonical] {
            let meta = InventoryMeta::read(path).unwrap();
            let (bytes, logical) = attributed_bytes(&meta, path, &owners);
            record_file_detail(&run, &mut progress, path, bytes, logical);
        }
        flush_file_details(&run, &mut progress);
        normalize_hardlink_ownership(&run, &owners, std::slice::from_ref(&root));
        let details = run.file_details.lock().unwrap();
        assert_eq!(details.rows[&string(&first)], (0, 0));
        assert_eq!(
            details.rows[&string(&canonical)].0,
            allocated(&fs::symlink_metadata(&canonical).unwrap())
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn comparison_preserves_growth_and_reduction_without_parent_cancellation() {
        let before = comparison_fixture(&[
            ("/comparison-fixture", 200, 3, true),
            ("/comparison-fixture/a", 10, 1, true),
            ("/comparison-fixture/b", 100, 1, true),
        ]);
        let after = comparison_fixture(&[
            ("/comparison-fixture", 220, 3, true),
            ("/comparison-fixture/a", 110, 1, true),
            ("/comparison-fixture/b", 20, 1, true),
        ]);
        let result = compare_fixture(&before, &after, None);
        assert_eq!(
            (
                result.growth_bytes,
                result.reduction_bytes,
                result.net_bytes
            ),
            (100, 80, 20)
        );
        assert_eq!(result.entries.len(), 2);
        let scoped = compare_fixture(&before, &after, Some(Path::new("/comparison-fixture/b")));
        assert_eq!((scoped.growth_bytes, scoped.reduction_bytes), (0, 80));
    }
    #[test]
    fn comparison_proves_new_deleted_directories_without_zero_filling_index_gaps() {
        let before = comparison_fixture(&[
            ("/comparison-fixture", 120, 2, true),
            ("/comparison-fixture/old", 100, 1, true),
        ]);
        let after = comparison_fixture(&[
            ("/comparison-fixture", 70, 2, true),
            ("/comparison-fixture/new", 50, 1, true),
        ]);
        let result = compare_fixture(&before, &after, None);
        assert_eq!((result.growth_bytes, result.reduction_bytes), (50, 100));
        let mut missing_index = after.clone();
        missing_index.index.remove("/comparison-fixture/new");
        // This retained row is not evidence that the other snapshot lacks it:
        // current root.directory_count proves its direct index is incomplete.
        let result = compare_fixture(&before, &missing_index, None);
        assert!(!result.entries.iter().any(|row| row.path.ends_with("/old")));
        assert_eq!((result.growth_bytes, result.reduction_bytes), (0, 50));
        assert!(result.limited);
    }
    #[test]
    fn cloud_boundary_check_keeps_nested_exclusions_and_ordinary_names() {
        for path in [
            "/fixture/Library/CloudStorage",
            "/fixture/a/Library/Mobile Documents",
            "/fixture/CloudStorage",
            "/fixture/Library/ordinary",
            "/fixture/a/CloudStorage/file",
        ] {
            let path = Path::new(path);
            assert_eq!(excluded_child(path), excluded(path));
        }
        let root = fixture();
        let cloud = root.join("Library/CloudStorage/nested");
        fs::create_dir_all(&cloud).unwrap();
        fs::write(cloud.join("excluded"), [1; 4096]).unwrap();
        let scan = fixture_run(&cloud);
        scan_roots(scan.clone(), vec![cloud]);
        let snapshot = scan.snapshot.lock().unwrap();
        assert_eq!(
            (snapshot.scanned_files, snapshot.scanned_directories),
            (0, 0)
        );
        assert!(snapshot
            .issues
            .iter()
            .any(|issue| issue.kind == "cloud-excluded"));
        drop(snapshot);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn running_comparison_keeps_only_archived_pair_and_invalidates_on_eviction_or_completion() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let first = fixture_run(&root);
        let first_id = unique_id(&first, "refresh-pair-first");
        scan_roots(first.clone(), vec![root.clone()]);
        let saved_active = registry().lock().unwrap().active.replace(first_id);
        write_cache(&key, &first, false);
        fs::write(root.join("growth"), [1; 8192]).unwrap();
        let second = fixture_run(&root);
        let second_id = unique_id(&second, "refresh-pair-second");
        scan_roots(second.clone(), vec![root.clone()]);
        registry().lock().unwrap().active = Some(second_id);
        write_cache(&key, &second, false);
        let third = fixture_run(&root);
        let third_id = unique_id(&third, "refresh-pair-running");
        // Partial counters must never enter the comparison result.
        third.snapshot.lock().unwrap().allocated_bytes = u64::MAX / 2;
        {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert(third_id.clone(), third.clone());
            reg.active = Some(third_id.clone());
        }
        let result = get_disk_scan_comparison(third_id.clone(), Some(string(&root))).unwrap();
        assert_eq!(result.status, "ready");
        assert!(result.refreshing);
        assert_eq!(
            result.current_started_at_ms,
            second.snapshot.lock().unwrap().started_at_ms
        );
        assert_eq!(result.growth_bytes, 8192);
        assert_eq!(
            get_disk_scan_comparison(third_id.clone(), Some(string(&root)))
                .unwrap()
                .growth_bytes,
            8192
        );
        // Eviction invalidates an otherwise memoized result.
        fs::remove_file(previous_cache_file(&key).unwrap()).unwrap();
        assert_eq!(
            get_disk_scan_comparison(third_id.clone(), Some(string(&root)))
                .unwrap()
                .status,
            "scanning"
        );
        let mut value = cache_value(&key, &first);
        fs::write(
            previous_cache_file(&key).unwrap(),
            cache_bytes(&mut value, MAX_CACHE_FILE_BYTES).unwrap(),
        )
        .unwrap();
        // A single complete archive is not a usable growth pair.
        fs::remove_file(cache_file(&key).unwrap()).unwrap();
        assert_eq!(
            get_disk_scan_comparison(third_id.clone(), Some(string(&root)))
                .unwrap()
                .status,
            "scanning"
        );
        let mut value = cache_value(&key, &second);
        fs::write(
            cache_file(&key).unwrap(),
            cache_bytes(&mut value, MAX_CACHE_FILE_BYTES).unwrap(),
        )
        .unwrap();
        // Once the successor completes, its archived comparison replaces the old pair.
        third.snapshot.lock().unwrap().allocated_bytes = 0;
        scan_roots(third.clone(), vec![root.clone()]);
        let fresh = get_disk_scan_comparison(third_id.clone(), Some(string(&root))).unwrap();
        assert_eq!(fresh.status, "ready");
        assert!(!fresh.refreshing);
        assert_eq!(
            fresh.current_started_at_ms,
            third.snapshot.lock().unwrap().started_at_ms
        );
        assert_eq!(fresh.growth_bytes, 0);
        let mut reg = registry().lock().unwrap();
        reg.active = saved_active;
        reg.runs.remove(&third_id);
        reg.cached.remove(&key);
        reg.comparisons.retain(|entry| entry.scan_id != third_id);
        drop(reg);
        for file in [
            cache_file(&key),
            previous_cache_file(&key),
            checkpoint_file(&key),
        ]
        .into_iter()
        .flatten()
        {
            let _ = fs::remove_file(file);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn comparison_generation_tracks_replacement_not_recency_and_rejects_raced_retention() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let key = format!("comparison-generation-{}-{}", std::process::id(), now_ms());
        let current = cache_file(&key).unwrap();
        let previous = previous_cache_file(&key).unwrap();
        fs::create_dir_all(current.parent().unwrap()).unwrap();
        fs::write(&current, [1, 2]).unwrap();
        fs::write(&previous, [3, 4]).unwrap();
        let generation = comparison_generation(&key);
        assert!(generation.is_some());
        touch_cache(&current);
        touch_cache(&previous);
        #[cfg(unix)]
        assert!(generation == comparison_generation(&key));
        let replacement = current.with_extension("replace-tmp");
        fs::write(&replacement, [5, 6]).unwrap();
        fs::rename(replacement, &current).unwrap();
        assert!(generation != comparison_generation(&key));
        let cache = comparison_fixture(&[("/comparison-fixture", 100, 1, true)]);
        let result = compare_fixture(&cache, &cache, None);
        retain_comparison("generation-race", None, &key, generation, &result);
        assert!(!registry()
            .lock()
            .unwrap()
            .comparisons
            .iter()
            .any(|entry| entry.scan_id == "generation-race"));
        fs::remove_file(current).unwrap();
        fs::remove_file(previous).unwrap();
    }

    #[test]
    fn comparison_memoization_has_bounded_scope_and_memory_budgets() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let saved = std::mem::take(&mut registry().lock().unwrap().comparisons);
        let cache = comparison_fixture(&[("/comparison-fixture", 100, 1, true)]);
        let result = compare_fixture(&cache, &cache, None);
        for index in 0..MAX_COMPARISON_SCOPES * 3 {
            retain_comparison(
                "budget-fixture",
                Some(format!("/scope-{index}")),
                "fixture",
                None,
                &result,
            );
        }
        let mut reg = registry().lock().unwrap();
        assert_eq!(reg.comparisons.len(), MAX_COMPARISON_SCOPES);
        assert!(
            reg.comparisons
                .iter()
                .map(|entry| entry.bytes)
                .sum::<usize>()
                <= MAX_COMPARISON_MEMORY_BYTES
        );
        reg.comparisons = saved;
    }

    #[test]
    fn comparison_skips_unreadable_ancestors_but_keeps_known_common_subtrees() {
        let before = comparison_fixture(&[
            ("/comparison-fixture", 100, 3, false),
            ("/comparison-fixture/known", 30, 1, true),
            ("/comparison-fixture/private", 70, 1, true),
        ]);
        let after = comparison_fixture(&[
            ("/comparison-fixture", 50, 2, false),
            ("/comparison-fixture/known", 50, 1, true),
        ]);
        let result = compare_fixture(&before, &after, None);
        assert_eq!((result.growth_bytes, result.reduction_bytes), (20, 0));
        assert!(result.limited);
        let unavailable = compare_fixture(
            &before,
            &after,
            Some(Path::new("/comparison-fixture/private")),
        );
        assert_eq!(unavailable.status, "unavailable");
    }
    #[test]
    fn comparison_sample_churn_is_aggregate_and_matched_files_preserve_opposite_changes() {
        let mut before = comparison_fixture(&[("/comparison-fixture", 300, 1, true)]);
        let mut after = comparison_fixture(&[("/comparison-fixture", 320, 1, true)]);
        for (cache, rows) in [
            (
                &mut before,
                vec![("growing", 10), ("shrinking", 100), ("old-sample", 90)],
            ),
            (
                &mut after,
                vec![("growing", 110), ("shrinking", 20), ("new-sample", 90)],
            ),
        ] {
            for (name, bytes) in rows {
                let mut row = new_entry(&Path::new("/comparison-fixture").join(name), false);
                row.allocated_bytes = bytes;
                row.complete = true;
                cache.snapshot.entries.push(row);
            }
        }
        let result = compare_fixture(&before, &after, None);
        assert_eq!((result.growth_bytes, result.reduction_bytes), (100, 80));
        assert!(result
            .entries
            .iter()
            .all(|row| !row.path.contains("sample")));
        assert!(result.entries.iter().all(|row| row.kind == "file"));
    }
    #[test]
    fn comparison_nearest_common_forest_handles_missing_intermediates_and_prefix_siblings() {
        let before = comparison_fixture(&[
            ("/comparison-fixture", 120, 5, true),
            ("/comparison-fixture/a", 80, 3, true),
            ("/comparison-fixture/a/deep/leaf", 20, 1, true),
            ("/comparison-fixture/a-sibling", 40, 1, true),
        ]);
        let after = comparison_fixture(&[
            ("/comparison-fixture", 140, 5, true),
            ("/comparison-fixture/a", 100, 3, true),
            ("/comparison-fixture/a/deep/leaf", 40, 1, true),
            ("/comparison-fixture/a-sibling", 40, 1, true),
        ]);
        let result = compare_fixture(&before, &after, None);
        assert_eq!((result.growth_bytes, result.reduction_bytes), (20, 0));
        assert_eq!(result.entries.len(), 1);
        assert!(result.entries[0].path.ends_with("/leaf"));
    }
    #[test]
    fn comparison_rejects_incompatible_or_legacy_scan_index_policies() {
        let current = comparison_fixture(&[("/comparison-fixture", 100, 1, true)]);
        let mut baseline = current.clone();
        baseline.snapshot.index_policy_version = 0;
        assert_eq!(
            compare_fixture(&baseline, &current, None).status,
            "unavailable"
        );
        baseline.snapshot.index_policy_version = INDEX_POLICY_VERSION + 1;
        assert_eq!(
            compare_fixture(&baseline, &current, None).status,
            "unavailable"
        );
    }
    #[test]
    fn comparison_baseline_rotation_survives_restart_and_ignores_same_id_checkpoints_and_stale_writers(
    ) {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let first = fixture_run(&root);
        let first_id = unique_id(&first, "baseline-first");
        scan_roots(first.clone(), vec![root.clone()]);
        let second = fixture_run(&root);
        let second_id = unique_id(&second, "baseline-second");
        scan_roots(second.clone(), vec![root.clone()]);
        let previous_active = registry().lock().unwrap().active.replace(first_id.clone());
        write_cache(&key, &first, false);
        assert!(!previous_cache_file(&key).unwrap().exists());
        registry().lock().unwrap().active = Some(second_id.clone());
        write_cache(&key, &second, true);
        assert!(!previous_cache_file(&key).unwrap().exists());
        write_cache(&key, &second, false);
        let previous = previous_cache_file(&key).unwrap();
        assert_eq!(
            read_cache_at(&previous, &key, false)
                .unwrap()
                .snapshot
                .scan_id,
            first_id
        );
        // Registry-free disk reload simulates a restarted sidecar.
        registry().lock().unwrap().cached.remove(&key);
        let restored = run_from_cache(
            read_cache_at(&cache_file(&key).unwrap(), &key, false).unwrap(),
            true,
        );
        assert_eq!(restored.snapshot.lock().unwrap().scan_id, second_id);
        write_cache(&key, &second, false);
        write_cache(&key, &second, true);
        write_cache(&key, &first, false);
        assert_eq!(
            read_cache_at(&previous, &key, false)
                .unwrap()
                .snapshot
                .scan_id,
            first_id
        );
        assert_eq!(
            read_cache_at(&cache_file(&key).unwrap(), &key, false)
                .unwrap()
                .snapshot
                .scan_id,
            second_id
        );
        assert!(cache_files(previous.parent().unwrap(), false)
            .unwrap()
            .iter()
            .any(|file| file.path == previous));
        fs::remove_dir_all(&root).unwrap();
        registry()
            .lock()
            .unwrap()
            .runs
            .insert(second_id.clone(), restored.clone());
        let from_archives =
            get_disk_scan_comparison(second_id.clone(), Some(string(&root))).unwrap();
        assert_eq!(from_archives.status, "ready");
        assert_eq!(
            from_archives.baseline_started_at_ms,
            Some(first.snapshot.lock().unwrap().started_at_ms)
        );
        assert_eq!(from_archives.growth_bytes, 0);
        restored.snapshot.lock().unwrap().status = "running".into();
        assert_eq!(
            get_disk_scan_comparison(second_id.clone(), None)
                .unwrap()
                .status,
            "scanning"
        );
        restored.snapshot.lock().unwrap().status = "cancelled".into();
        let after_stop = get_disk_scan_comparison(second_id.clone(), None).unwrap();
        assert_eq!(after_stop.status, "ready");
        assert_eq!(after_stop.current_id, from_archives.current_id);
        assert_eq!(after_stop.baseline_id, from_archives.baseline_id);
        restored.snapshot.lock().unwrap().status = "complete".into();
        restored.snapshot.lock().unwrap().freshness = "verified".into();
        fs::remove_file(&previous).unwrap();
        assert_eq!(
            get_disk_scan_comparison(second_id.clone(), None)
                .unwrap()
                .status,
            "no-baseline"
        );
        let mut registry = registry().lock().unwrap();
        registry.active = previous_active;
        registry.cached.remove(&key);
        registry.runs.remove(&second_id);
        drop(registry);
        for path in [
            cache_file(&key),
            previous_cache_file(&key),
            checkpoint_file(&key),
        ]
        .into_iter()
        .flatten()
        {
            let _ = fs::remove_file(path);
        }
    }
    #[test]
    fn accounts_allocated_bytes_and_nested_rows() {
        let root = fixture();
        let s = run_fixture(&root);
        assert_eq!(s.status, "complete");
        assert!(s.coverage_complete);
        assert_eq!(s.scanned_files, 1);
        assert!(
            s.allocated_bytes >= allocated(&fs::metadata(root.join("nested/child/data")).unwrap())
        );
        let row = s
            .entries
            .iter()
            .find(|e| e.path == string(&root.join("nested")))
            .unwrap();
        assert_eq!(row.logical_bytes, 16384);
        assert!(row.complete);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn never_follows_symlink_and_deduplicates_hardlinks() {
        use std::os::unix::fs::symlink;
        let root = fixture();
        let original = root.join("nested/child/data");
        fs::hard_link(&original, root.join("alias")).unwrap();
        symlink("/", root.join("escape")).unwrap();
        let s = run_fixture(&root);
        assert_eq!(s.scanned_files, 3);
        assert_eq!(s.logical_bytes, 16384 + 1);
        assert!(s.scanned_directories < 10);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn root_totals_remain_exact_when_largest_files_are_bounded() {
        let root = fixture();
        for n in 0..125 {
            fs::write(root.join(format!("file-{n}")), vec![1u8; 32]).unwrap();
        }
        let s = run_fixture(&root);
        assert_eq!(s.scanned_files, 126);
        assert_eq!(
            s.entries.iter().filter(|e| e.kind == "file").count(),
            MAX_LARGE_FILES
        );
        let summary = s.entries.iter().find(|e| e.path == string(&root)).unwrap();
        assert_eq!(summary.allocated_bytes, s.allocated_bytes);
        assert_eq!(summary.logical_bytes, s.logical_bytes);
        assert_eq!(summary.file_count, 126);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn rejects_outside_scope_and_relative_paths() {
        assert!(validated_roots(Some("/etc".into())).is_err());
        assert!(validated_roots(Some("relative".into())).is_err());
    }
    #[test]
    fn issue_details_are_bounded_but_count_is_exact() {
        let root = fixture();
        let mut s = run_fixture(&root);
        for _ in 0..123 {
            issue(&mut s, &root, "test", "gap".into());
        }
        assert_eq!(s.issue_count, 123);
        assert_eq!(s.issues.len(), MAX_ISSUES);
        fs::remove_dir_all(root).unwrap();
    }
    // Cache fixtures share registry, history catalog state and header-read counters.
    pub(super) static CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());
    fn cache_value(key: &str, run: &Run) -> Cache {
        let mut snapshot = run.snapshot.lock().unwrap().clone();
        snapshot.treemap_entries.clear();
        Cache {
            version: LEGACY_CACHE_VERSION,
            key: key.into(),
            snapshot,
            index: run.index.lock().unwrap().clone(),
            index_complete: run.index_complete.load(Ordering::Relaxed),
            file_details: run.file_details.lock().unwrap().clone(),
        }
    }
    fn lazy_index_state(run: &Run) -> LazyIndexState {
        *run.lazy_index.get().unwrap().state.lock().unwrap()
    }

    fn unsealed_v4_header(bytes: &[u8]) -> Vec<u8> {
        let header_end = 12 + u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let mut header: serde_json::Value = serde_json::from_slice(&bytes[12..header_end]).unwrap();
        let fields = header.as_object_mut().unwrap();
        assert!(fields.remove("navigation_index_seal").is_some());
        assert!(fields.remove("navigation_projection_omitted").is_some());
        let header = serde_json::to_vec(&header).unwrap();
        [
            &bytes[..8],
            &(header.len() as u32).to_le_bytes(),
            &header,
            &bytes[header_end..],
        ]
        .concat()
    }
    fn unique_id(run: &Run, suffix: &str) -> String {
        let mut s = run.snapshot.lock().unwrap();
        s.scan_id = format!("fixture-{}-{}-{suffix}", std::process::id(), now_ms());
        s.scan_id.clone()
    }
    fn publish_history_fixture(root: &Path, label: &str, time: u64) -> (Arc<Run>, String) {
        publish_history_endpoint(root, label, time, None)
    }
    fn publish_history_endpoint(
        root: &Path,
        label: &str,
        time: u64,
        background: Option<&str>,
    ) -> (Arc<Run>, String) {
        let mut run = fixture_run(root);
        Arc::get_mut(&mut run).unwrap().compact.background = background.map(str::to_owned);
        let id = unique_id(&run, label);
        run.snapshot.lock().unwrap().started_at_ms = time;
        scan_roots(run.clone(), vec![root.to_path_buf()]);
        run.snapshot.lock().unwrap().updated_at_ms = time + 20;
        let key = cache_key(&[root.to_path_buf()], true);
        {
            let mut reg = registry().lock().unwrap();
            reg.active = Some(id.clone());
            reg.runs.insert(id.clone(), run.clone());
        }
        write_cache(&key, &run, false);
        run.finalized.store(true, Ordering::Relaxed);
        (run, id)
    }
    fn history_fixture_cleanup(root: &Path, saved_active: Option<String>) {
        for protected in [false, true] {
            let key = cache_key(&[root.to_path_buf()], protected);
            for policy in [INDEX_POLICY_VERSION, INDEX_POLICY_VERSION + 1] {
                for row in history::records(&key, policy) {
                    if let Some(path) = row.path() {
                        let _ = fs::remove_file(path);
                    }
                }
            }
            for path in [
                cache_file(&key),
                previous_cache_file(&key),
                checkpoint_file(&key),
            ]
            .into_iter()
            .flatten()
            {
                let _ = fs::remove_file(path);
            }
            registry()
                .lock()
                .unwrap()
                .comparisons
                .retain(|entry| entry.key != key);
            registry().lock().unwrap().cached.remove(&key);
        }
        let mut reg = registry().lock().unwrap();
        reg.active = saved_active;
        reg.runs
            .retain(|_, run| run.snapshot.lock().unwrap().roots != vec![string(root)]);
        drop(reg);
        fs::remove_dir_all(root).unwrap();
        history::reset_memory();
    }
    fn local_history_noon(days_ago: i64) -> u64 {
        use chrono::TimeZone;
        let date = chrono::Local::now().date_naive() - chrono::Duration::days(days_ago);
        chrono::Local
            .from_local_datetime(&date.and_hms_opt(12, 0, 0).unwrap())
            .single()
            .unwrap()
            .timestamp_millis() as u64
    }
    #[test]
    fn silent_flush_keeps_the_current_when_its_pin_cannot_be_archived() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let saved = registry().lock().unwrap().active.clone();
        let today = local_history_noon(0);
        let (original, first) = publish_history_fixture(&root, "anchor", today);
        let id = history::snapshot_id(&key, &original.snapshot.lock().unwrap());
        let current = cache_file(&key).unwrap();
        let destination = current.with_file_name(format!("retained-{id}.json"));
        fs::create_dir(&destination).unwrap();
        let (next, second) = publish_history_endpoint(&root, "retry", today + 1000, Some(&first));
        assert_eq!(
            read_cache_at(&current, &key, false)
                .unwrap()
                .snapshot
                .scan_id,
            first
        );
        fs::remove_dir(&destination).unwrap();
        assert!(write_cache(&key, &next, false));
        assert_eq!(
            read_cache_at(&current, &key, false)
                .unwrap()
                .snapshot
                .scan_id,
            second
        );
        assert_eq!(
            read_cache_at(&destination, &key, false)
                .unwrap()
                .snapshot
                .scan_id,
            first
        );
        history_fixture_cleanup(&root, saved);
    }
    #[test]
    fn silent_flush_preserves_last_prior_day_and_selected_current_without_rotating_previous() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let saved = registry().lock().unwrap().active.clone();
        let (_, adjacent) = publish_history_fixture(&root, "first", local_history_noon(3));
        let (_, last) = publish_history_fixture(&root, "last", local_history_noon(2));
        let day_id = list_disk_scan_history(last.clone())
            .unwrap()
            .current
            .unwrap()
            .id;
        let today = local_history_noon(0);
        let (_, first) = publish_history_endpoint(&root, "first-today", today, Some(&last));
        let listing = list_disk_scan_history(first.clone()).unwrap();
        assert!(listing.snapshots.iter().any(|row| row.id == day_id));
        let selected = listing.current.unwrap().id;
        history::select(&key, INDEX_POLICY_VERSION, &selected);
        let (_, second) =
            publish_history_endpoint(&root, "second-today", today + 1000, Some(&first));
        let (_, latest) =
            publish_history_endpoint(&root, "third-today", today + 2000, Some(&second));
        history::reset_memory();
        let listing = list_disk_scan_history(latest.clone()).unwrap();
        assert_eq!(
            listing.snapshots.len(),
            3,
            "only adjacent, day and selected"
        );
        assert_eq!(
            read_cache_at(&previous_cache_file(&key).unwrap(), &key, false)
                .unwrap()
                .snapshot
                .scan_id,
            adjacent
        );
        for pin in [day_id, selected] {
            let comparison =
                get_disk_scan_comparison_with_baseline(latest.clone(), None, Some(pin.clone()))
                    .unwrap();
            assert_eq!(comparison.status, "ready");
            assert_eq!(comparison.baseline_id, Some(pin));
        }
        history_fixture_cleanup(&root, saved);
    }
    #[test]
    fn optional_index_and_checkpoint_pressure_keep_complete_history() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let saved = registry().lock().unwrap().active.clone();
        let (_, previous_id) = publish_history_fixture(&root, "pressure-previous", 100);
        let (_, current_id) = publish_history_fixture(&root, "pressure-current", 200);
        let key = cache_key(std::slice::from_ref(&root), true);
        let current = cache_file(&key).unwrap();
        let previous = previous_cache_file(&key).unwrap();
        let directory = current.parent().unwrap();
        {
            let _storage = cache_storage_lock().lock().unwrap();
            let full_budget = configured_cache_limit() * MIB - CATALOG_RESERVE_BYTES;
            assert!(reserve_incremental_bytes(
                &current.with_extension("index.sqlite"),
                full_budget
            )
            .is_err());
            let checkpoint = checkpoint_file(&key).unwrap();
            assert!(trim_cache_directory_with_policy(
                directory,
                Some(&checkpoint),
                0,
                usize::MAX,
                false,
                &[]
            )
            .is_err());
            assert_eq!(
                read_cache_at(&current, &key, false)
                    .unwrap()
                    .snapshot
                    .scan_id,
                current_id
            );
            assert_eq!(
                read_cache_at(&previous, &key, false)
                    .unwrap()
                    .snapshot
                    .scan_id,
                previous_id
            );
        }
        history_fixture_cleanup(&root, saved);
    }

    #[test]
    fn failed_history_publication_reports_unsaved_and_retry_rotates_old_endpoint() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let saved = registry().lock().unwrap().active.clone();
        let (_, original_id) = publish_history_fixture(&root, "write-original", 100);
        let original = list_disk_scan_history(original_id.clone())
            .unwrap()
            .current
            .unwrap();
        let key = cache_key(std::slice::from_ref(&root), true);
        let previous = previous_cache_file(&key).unwrap();
        // A directory here forces the old-endpoint archival rename to fail.
        fs::create_dir(&previous).unwrap();
        fs::write(root.join("new-data"), [1; 4096]).unwrap();
        let failed = fixture_run(&root);
        let failed_id = unique_id(&failed, "write-failed");
        scan_roots(failed.clone(), vec![root.clone()]);
        {
            let mut reg = registry().lock().unwrap();
            reg.active = Some(failed_id.clone());
            reg.runs.insert(failed_id.clone(), failed);
        }
        let measured = get_disk_scan(failed_id.clone()).unwrap();
        assert_eq!(measured.status, "complete");
        assert_eq!(measured.freshness, "verified");
        assert_eq!(
            serde_json::to_value(measured).unwrap()["historySaveFailed"],
            true
        );
        assert_eq!(
            list_disk_scan_history(failed_id).unwrap().current,
            Some(original.clone())
        );
        assert_eq!(read_cache(&key).unwrap().snapshot.scan_id, original_id);

        fs::remove_dir(&previous).unwrap();
        let (_, retry_id) = publish_history_fixture(&root, "write-retry", 300);
        assert!(!get_disk_scan(retry_id.clone()).unwrap().history_save_failed);
        let history = list_disk_scan_history(retry_id.clone()).unwrap();
        assert_ne!(history.current, Some(original.clone()));
        assert!(history.snapshots.contains(&original));
        assert_eq!(
            get_disk_scan_comparison(retry_id, None)
                .unwrap()
                .growth_bytes,
            allocated(&fs::metadata(root.join("new-data")).unwrap())
        );
        history_fixture_cleanup(&root, saved);
    }

    #[test]
    fn stopped_and_failed_refresh_can_still_compare_the_saved_pair() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let saved = registry().lock().unwrap().active.clone();
        let (_, first_id) = publish_history_fixture(&root, "saved-start", 100);
        let baseline = list_disk_scan_history(first_id).unwrap().current.unwrap();
        fs::write(root.join("growth-data"), [1; 4096]).unwrap();
        let (_, second_id) = publish_history_fixture(&root, "saved-end", 200);
        let pair =
            get_disk_scan_comparison_with_baseline(second_id, None, Some(baseline.id.clone()))
                .unwrap();
        assert_eq!(pair.status, "ready");
        for status in ["cancelled", "failed"] {
            let attempt = fixture_run(&root);
            let attempt_id = unique_id(&attempt, status);
            {
                let mut snapshot = attempt.snapshot.lock().unwrap();
                snapshot.status = status.into();
                snapshot.freshness = "partial".into();
            }
            attempt.finalized.store(true, Ordering::Release);
            registry()
                .lock()
                .unwrap()
                .runs
                .insert(attempt_id.clone(), attempt);
            let comparison =
                get_disk_scan_comparison_with_baseline(attempt_id, None, Some(baseline.id.clone()))
                    .unwrap();
            assert_eq!(comparison.status, "ready");
            assert_eq!(comparison.current_id, pair.current_id);
            assert_eq!(comparison.baseline_id, pair.baseline_id);
            assert_eq!(comparison.growth_bytes, pair.growth_bytes);
            assert!(!comparison.refreshing);
        }
        history_fixture_cleanup(&root, saved);
    }
    #[test]
    fn history_keeps_cross_day_endpoints_instead_of_summing_intermediate_growth() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let saved = registry().lock().unwrap().active.clone();
        let a = root.join("a");
        let b = root.join("b");
        fs::write(&a, vec![1; 40 * 1024]).unwrap();
        fs::write(&b, vec![2; 60 * 1024]).unwrap();
        let a_before = allocated(&fs::metadata(&a).unwrap());
        let b_before = allocated(&fs::metadata(&b).unwrap());
        let (_, first_id) =
            publish_history_fixture(&root, "history-yesterday", local_history_noon(1));
        let first = list_disk_scan_history(first_id).unwrap();
        let baseline = first.current.unwrap();
        assert!(first.snapshots.is_empty());
        let mut latest = String::new();
        for (index, (a_size, b_size)) in [
            (70, 60),
            (50, 60),
            (100, 40),
            (100, 40),
            (100, 40),
            (100, 40),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(&a, vec![1; a_size * 1024]).unwrap();
            fs::write(&b, vec![2; b_size * 1024]).unwrap();
            if index == 0 {
                fs::write(root.join("transient"), vec![3; 64 * 1024]).unwrap();
            }
            if index == 1 {
                fs::remove_file(root.join("transient")).unwrap();
            }
            latest = publish_history_fixture(
                &root,
                &format!("history-today-{index}"),
                local_history_noon(0) + index as u64 * 1000,
            )
            .1;
        }
        let listing = list_disk_scan_history(latest.clone()).unwrap();
        assert!(listing
            .snapshots
            .iter()
            .any(|summary| summary.id == baseline.id));
        let result =
            get_disk_scan_comparison_with_baseline(latest.clone(), None, Some(baseline.id.clone()))
                .unwrap();
        assert_eq!(result.status, "ready");
        assert_eq!(result.baseline_id.as_deref(), Some(baseline.id.as_str()));
        assert_eq!(
            result.growth_bytes,
            allocated(&fs::metadata(&a).unwrap()) - a_before
        );
        assert_eq!(
            result.reduction_bytes,
            b_before - allocated(&fs::metadata(&b).unwrap())
        );
        assert_eq!(
            result.net_bytes,
            (result.growth_bytes - result.reduction_bytes) as i64
        );
        assert!(result
            .entries
            .iter()
            .all(|row| !row.path.ends_with("transient")));
        assert_eq!(
            get_disk_scan_comparison(latest.clone(), None)
                .unwrap()
                .growth_bytes,
            0
        );
        // A real process restart reloads only validated retained metadata and yields
        // the same endpoint result, rather than summing the sequence's positives.
        history::reset_memory();
        registry().lock().unwrap().comparisons.clear();
        let reloaded = list_disk_scan_history(latest.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&listing).unwrap(),
            serde_json::to_value(&reloaded).unwrap()
        );
        let again =
            get_disk_scan_comparison_with_baseline(latest.clone(), None, Some(baseline.id.clone()))
                .unwrap();
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::to_value(&again).unwrap()
        );
        let running = fixture_run(&root);
        let running_id = unique_id(&running, "history-partial-successor");
        running.snapshot.lock().unwrap().allocated_bytes = u64::MAX / 2;
        registry()
            .lock()
            .unwrap()
            .runs
            .insert(running_id.clone(), running.clone());
        let running_list = list_disk_scan_history(running_id.clone()).unwrap();
        assert_eq!(
            running_list.current.unwrap().id,
            result.current_id.clone().unwrap()
        );
        let during = get_disk_scan_comparison_with_baseline(
            running_id.clone(),
            None,
            Some(baseline.id.clone()),
        )
        .unwrap();
        assert_eq!(during.status, "ready");
        assert!(during.refreshing);
        assert_eq!(
            (during.growth_bytes, during.reduction_bytes),
            (result.growth_bytes, result.reduction_bytes)
        );
        assert_eq!(during.current_id, result.current_id);
        running.snapshot.lock().unwrap().status = "cancelled".into();
        running.finalized.store(true, Ordering::Relaxed);
        assert_eq!(
            get_disk_scan_comparison_with_baseline(running_id, None, Some(baseline.id))
                .unwrap()
                .status,
            "ready"
        );
        history_fixture_cleanup(&root, saved);
    }
    #[test]
    fn history_retains_first_today_and_explicit_middle_selection_under_scan_count_pressure() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let saved = registry().lock().unwrap().active.clone();
        let key = cache_key(std::slice::from_ref(&root), true);
        let (_, first_id) =
            publish_history_fixture(&root, "history-first-today", local_history_noon(0));
        let first = list_disk_scan_history(first_id)
            .unwrap()
            .current
            .unwrap()
            .id;
        let mut latest = String::new();
        let mut pinned = String::new();
        for index in 1..28 {
            latest = publish_history_fixture(
                &root,
                &format!("history-pressure-{index}"),
                local_history_noon(0) + index * 1000,
            )
            .1;
            if index == 5 {
                pinned = list_disk_scan_history(latest.clone())
                    .unwrap()
                    .current
                    .unwrap()
                    .id;
            }
            if index == 6 {
                assert_eq!(
                    get_disk_scan_comparison_with_baseline(
                        latest.clone(),
                        None,
                        Some(pinned.clone())
                    )
                    .unwrap()
                    .status,
                    "ready"
                );
                history::reset_memory(); // The selection pin survives catalog reload.
            }
        }
        let listing = list_disk_scan_history(latest.clone()).unwrap();
        assert!(listing.snapshots.iter().any(|summary| summary.id == first));
        assert!(listing.snapshots.iter().any(|summary| summary.id == pinned));
        assert!(
            cache_files(&cache_directory().unwrap(), false)
                .unwrap()
                .iter()
                .filter(|file| file
                    .path
                    .extension()
                    .is_some_and(|extension| extension == "json"))
                .count()
                <= MAX_CACHE_FILES
        );
        assert_eq!(
            get_disk_scan_comparison_with_baseline(latest.clone(), None, Some(pinned.clone()))
                .unwrap()
                .status,
            "ready"
        );
        // A tighter honest limit keeps selected + current when they fit, even
        // though other day representatives and adjacent history must be lost.
        let current = cache_file(&key).unwrap();
        trim_cache_directory(&cache_directory().unwrap(), Some(&current), 64 * MIB, 2).unwrap();
        history::reset_memory();
        assert_eq!(
            get_disk_scan_comparison_with_baseline(latest.clone(), None, Some(pinned.clone()))
                .unwrap()
                .status,
            "ready"
        );
        assert_eq!(
            get_disk_scan_comparison_with_baseline(latest.clone(), None, Some(first))
                .unwrap()
                .status,
            "baseline-unavailable"
        );
        let selected = history::records(&key, INDEX_POLICY_VERSION)
            .into_iter()
            .find(|row| row.summary.id == pinned)
            .unwrap();
        fs::remove_file(selected.path().unwrap()).unwrap();
        assert_eq!(
            get_disk_scan_comparison_with_baseline(latest, None, Some(pinned))
                .unwrap()
                .status,
            "baseline-unavailable"
        );
        history_fixture_cleanup(&root, saved);
    }
    #[test]
    fn history_catalog_loss_corruption_symlinks_and_scope_policy_never_fabricate_snapshots() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let saved = registry().lock().unwrap().active.clone();
        let key = cache_key(std::slice::from_ref(&root), true);
        let (_, first) =
            publish_history_fixture(&root, "history-recovery-first", local_history_noon(2));
        let baseline = list_disk_scan_history(first).unwrap().current.unwrap().id;
        let mut latest = String::new();
        for index in 0..3 {
            latest = publish_history_fixture(
                &root,
                &format!("history-recovery-{index}"),
                local_history_noon(0) + index * 1000,
            )
            .1;
        }
        let expected = list_disk_scan_history(latest.clone()).unwrap();
        let catalog = cache_directory().unwrap().join("history.catalog");
        fs::remove_file(&catalog).unwrap();
        history::reset_memory();
        assert_eq!(
            serde_json::to_value(&expected).unwrap(),
            serde_json::to_value(list_disk_scan_history(latest.clone()).unwrap()).unwrap()
        );
        fs::write(&catalog, b"corrupt catalog").unwrap();
        history::reset_memory();
        assert_eq!(
            serde_json::to_value(&expected).unwrap(),
            serde_json::to_value(list_disk_scan_history(latest.clone()).unwrap()).unwrap()
        );
        // A syntactically valid catalog cannot invent a timestamp or identity.
        let mut corrupt: serde_json::Value =
            serde_json::from_slice(&fs::read(&catalog).unwrap()).unwrap();
        corrupt["records"][0]["summary"]["updatedAtMs"] = serde_json::json!(u64::MAX);
        fs::write(&catalog, serde_json::to_vec(&corrupt).unwrap()).unwrap();
        history::reset_memory();
        assert_eq!(
            serde_json::to_value(&expected).unwrap(),
            serde_json::to_value(list_disk_scan_history(latest.clone()).unwrap()).unwrap()
        );
        let selected = history::records(&key, INDEX_POLICY_VERSION)
            .into_iter()
            .find(|row| row.summary.id == baseline)
            .unwrap();
        let path = selected.path().unwrap();
        let backup = path.with_extension("fixture-backup");
        fs::rename(&path, &backup).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&backup, &path).unwrap();
            assert_eq!(
                get_disk_scan_comparison_with_baseline(
                    latest.clone(),
                    None,
                    Some(baseline.clone())
                )
                .unwrap()
                .status,
                "baseline-unavailable"
            );
            fs::remove_file(&path).unwrap();
        }
        fs::rename(backup, path).unwrap();
        assert_eq!(
            get_disk_scan_comparison_with_baseline(
                latest.clone(),
                None,
                Some("../../foreign.json".into())
            )
            .unwrap()
            .status,
            "baseline-unavailable"
        );
        let other = fixture();
        let (_, other_id) =
            publish_history_fixture(&other, "history-other-scope", local_history_noon(0));
        assert_eq!(
            get_disk_scan_comparison_with_baseline(other_id, None, Some(baseline.clone()))
                .unwrap()
                .status,
            "baseline-unavailable"
        );
        let other_saved = registry().lock().unwrap().active.clone();
        history_fixture_cleanup(&other, other_saved);
        let source = registry()
            .lock()
            .unwrap()
            .runs
            .get(&latest)
            .unwrap()
            .clone();
        let mut basic = cache_value(&cache_key(std::slice::from_ref(&root), false), &source);
        basic.snapshot.scan_id = format!("basic-{latest}");
        let basic = run_from_cache(basic, false);
        let basic_id = basic.snapshot.lock().unwrap().scan_id.clone();
        registry()
            .lock()
            .unwrap()
            .runs
            .insert(basic_id.clone(), basic);
        assert_eq!(
            get_disk_scan_comparison_with_baseline(basic_id.clone(), None, Some(baseline.clone()))
                .unwrap()
                .status,
            "baseline-unavailable"
        );
        assert_ne!(
            list_disk_scan_history(basic_id).unwrap().scope_id,
            expected.scope_id
        );
        source.snapshot.lock().unwrap().index_policy_version += 1;
        assert_eq!(
            get_disk_scan_comparison_with_baseline(latest.clone(), None, Some(baseline.clone()))
                .unwrap()
                .status,
            "baseline-unavailable"
        );
        source.snapshot.lock().unwrap().index_policy_version = INDEX_POLICY_VERSION;
        source.snapshot.lock().unwrap().status = "cancelled".into();
        assert_eq!(
            get_disk_scan_comparison_with_baseline(latest, None, Some(baseline))
                .unwrap()
                .status,
            "ready"
        );
        history_fixture_cleanup(&root, saved);
    }
    #[test]
    fn history_missing_current_is_not_replaced_by_old_archive_and_corrupt_headers_are_not_reparsed()
    {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        // Indirect incremental fixtures also read the process-wide catalog.
        // Keep this counter interval exclusive; nested history calls are reentrant.
        let _storage = cache_storage_lock().lock().unwrap();
        let root = fixture();
        let saved = registry().lock().unwrap().active.clone();
        let key = cache_key(std::slice::from_ref(&root), true);
        let (_, first) =
            publish_history_fixture(&root, "history-current-first", local_history_noon(1));
        let baseline = list_disk_scan_history(first).unwrap().current.unwrap().id;
        let (_, latest) =
            publish_history_fixture(&root, "history-current-latest", local_history_noon(0));
        let expected = list_disk_scan_history(latest.clone())
            .unwrap()
            .current
            .unwrap();
        let current = cache_file(&key).unwrap();
        let backup = current.with_extension("fixture-backup");
        fs::rename(&current, &backup).unwrap();
        let missing = list_disk_scan_history(latest.clone()).unwrap();
        assert!(missing.current.is_none());
        assert!(missing
            .snapshots
            .iter()
            .any(|summary| summary.id == baseline));
        assert_ne!(
            get_disk_scan_comparison_with_baseline(latest.clone(), None, Some(baseline.clone()))
                .unwrap()
                .status,
            "ready"
        );
        // Corrupt and repair the same-size, multi-MiB file on the same inode.
        // Padding past the last section is invalid in CUBC, so put the test
        // padding in an uninterpreted detail string instead.
        let mut repair_value = decode_cache_bytes(&fs::read(&backup).unwrap()).unwrap();
        repair_value
            .file_details
            .rows
            .insert("x".repeat(2 * 1024 * 1024), (0, 0));
        let repaired = bounded_cache_bytes(&repair_value, MAX_CACHE_FILE_BYTES).unwrap();
        let mut corrupt = repaired.clone();
        corrupt[4] = 0;
        fs::write(&current, corrupt).unwrap();
        history::reset_memory();
        assert!(list_disk_scan_history(latest.clone())
            .unwrap()
            .current
            .is_none());
        let reads = history::header_reads();
        for _ in 0..5 {
            assert!(list_disk_scan_history(latest.clone())
                .unwrap()
                .current
                .is_none());
        }
        assert_eq!(reads, history::header_reads());
        // Same-inode repair changes mtime and retries a negative cached header.
        fs::write(&current, repaired).unwrap();
        assert_eq!(
            list_disk_scan_history(latest.clone())
                .unwrap()
                .current
                .unwrap(),
            expected
        );
        let reads = history::header_reads();
        for _ in 0..5 {
            assert!(list_disk_scan_history(latest.clone())
                .unwrap()
                .current
                .is_some());
        }
        assert_eq!(reads, history::header_reads());
        fs::remove_file(backup).unwrap();
        history_fixture_cleanup(&root, saved);
    }
    #[test]
    fn cache_hardlink_accounting_cannot_double_charge_or_claim_linked_bytes_freed() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let directory = root.join("allocation-budget");
        fs::create_dir(&directory).unwrap();
        let first = directory.join("first.json");
        let second = directory.join("second.json");
        fs::write(&first, vec![1; 16 * 1024]).unwrap();
        fs::hard_link(&first, &second).unwrap();
        let allocated = allocated(&fs::metadata(&first).unwrap());
        assert_eq!(
            cache_allocated_bytes(&cache_files(&directory, false).unwrap()),
            allocated
        );
        assert_eq!(
            trim_cache_directory(&directory, Some(&second), allocated, 1).unwrap(),
            allocated
        );
        assert!(!first.exists() && second.exists());
        assert!(trim_cache_directory(&directory, Some(&second), allocated - 1, 1).is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cached_allocations_use_saved_directory_rows_without_live_paths() {
        let root = fixture();
        let deep = root.join("nested/child/a/b/c/d/e");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("data"), [3u8; 8192]).unwrap();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let key = cache_key(std::slice::from_ref(&root), true);
        let cache = cache_value(&key, &run);
        let expected = cache.index[deep.to_str().unwrap()].allocated_bytes;
        let path = root.join("saved.json");
        fs::write(
            &path,
            bounded_cache_bytes(&cache, MAX_CACHE_FILE_BYTES).unwrap(),
        )
        .unwrap();
        let restored =
            run_from_reopened_cache(read_reopened_cache_at(&path, &key, false).unwrap(), true);
        let mut scan = restored.snapshot.lock().unwrap().clone();
        // Stress a full projection in which the indexed target is absent.
        scan.entries = (0..MAX_SHALLOW_DIRECTORY_ROWS)
            .map(|i| new_entry(&root.join(format!("entry-{i}")), true))
            .collect();
        scan.treemap_entries = (0..MAX_TREEMAP_ROWS)
            .map(|i| new_entry(&root.join(format!("treemap-{i}")), true))
            .collect();
        fs::remove_dir_all(root.join("nested")).unwrap();
        let mut paths: Vec<_> = (0..17).map(|i| root.join(format!("missing-{i}"))).collect();
        paths[1] = deep.clone();
        paths[16] = deep;
        let mut values = vec![None; paths.len()];
        values[1] = Some(expected);
        values[16] = Some(expected);
        assert_eq!(snapshot_allocations(&scan, &paths, Some(&restored)), values);
        fs::remove_dir_all(&root).unwrap();
        let start = Instant::now();
        for _ in 0..100 {
            assert_eq!(snapshot_allocations(&scan, &paths, Some(&restored)), values);
        }
        println!(
            "warm 17-path allocation lookup mean {:?}",
            start.elapsed() / 100
        );
    }
    #[test]
    fn deep_snapshot_navigation_uses_saved_index_after_fixture_is_removed() {
        let root = fixture();
        let deep = root.join("nested/child/a/b/c/d/e");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("payload"), [3u8; 8192]).unwrap();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        assert!(!run
            .snapshot
            .lock()
            .unwrap()
            .entries
            .iter()
            .any(|e| e.path == string(&deep)));
        let key = cache_key(std::slice::from_ref(&root), true);
        let cache_path = root.join("saved.json");
        fs::write(
            &cache_path,
            serde_json::to_vec(&cache_value(&key, &run)).unwrap(),
        )
        .unwrap();
        let restored = run_from_cache(read_cache_at(&cache_path, &key, false).unwrap(), true);
        let original_updated = restored.snapshot.lock().unwrap().updated_at_ms;
        fs::remove_dir_all(&root).unwrap();
        let view = snapshot_view(&restored, &string(&deep)).unwrap();
        assert!(view.view_detail_complete);
        assert_eq!(view.logical_bytes, 8192);
        assert_eq!(view.scanned_files, 1);
        assert_eq!(view.scan_id, "fixture");
        assert_eq!(view.updated_at_ms, original_updated);
        assert_eq!(view.source_roots, Some(vec![string(&root)]));
        assert_eq!(view.roots, vec![string(&deep)]);
        assert!(view
            .entries
            .iter()
            .all(|e| e.path == string(&deep) || e.parent_path == string(&deep)));
        assert!(snapshot_view(&restored, &string(&root.join("not-indexed")))
            .unwrap_err()
            .starts_with("not-indexed:"));
        assert!(snapshot_view(&restored, &string(&root.join("nested/../escape"))).is_err());
        assert!(snapshot_view(&restored, "/outside-source").is_err());
        assert!(!restored.cancelled.load(Ordering::Relaxed));
    }
    #[test]
    #[cfg(unix)]
    fn snapshot_subdirectories_keep_source_hardlink_ownership() {
        let root = fixture();
        let first = root.join("first");
        let second = root.join("second/deeper");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(first.join("original"), [1u8; 12288]).unwrap();
        fs::hard_link(first.join("original"), second.join("alias")).unwrap();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let a = snapshot_view(&run, &string(&first)).unwrap();
        let b = snapshot_view(&run, &string(&second)).unwrap();
        assert_eq!(a.logical_bytes + b.logical_bytes, 12288);
        assert!(a.logical_bytes == 0 || b.logical_bytes == 0);
        assert_eq!(a.scanned_files, 1);
        assert_eq!(b.scanned_files, 1);
        assert_eq!(
            snapshot_view(&run, &string(&first)).unwrap().logical_bytes,
            a.logical_bytes
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn hardlink_directory_and_sample_ownership_is_independent_of_worker_encounter_order() {
        let root = fixture();
        let first = root.join("a-owner/deeper");
        let second = root.join("z-alias/deeper");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let canonical = first.join("payload");
        let alias = second.join("payload");
        fs::write(&canonical, [1u8; 12288]).unwrap();
        fs::hard_link(&canonical, &alias).unwrap();
        let metadata = InventoryMeta::read(&canonical).unwrap();
        let measure_in_order = |reverse: bool| {
            let run = fixture_run(&root);
            assert!(run.recorder.lock().unwrap().is_none());
            let seen = Mutex::new(HardlinkOwners::new());
            let mut jobs = Vec::new();
            queue_root(&run, &root, &seen, 0, None, |job| {
                jobs.push(job);
                true
            });
            jobs.sort_by(|a, b| a.path.cmp(&b.path));
            if reverse {
                jobs.reverse();
            }
            for job in jobs {
                scan_queued_subtree(&run, &job, &root, &seen, true);
            }
            // The ledger retains one record for the linked identity, regardless
            // of encounter order or the ordinary files in the scope.
            assert_eq!(seen.lock().unwrap().len(), 1);
            let totals = {
                let snapshot = run.snapshot.lock().unwrap();
                (
                    snapshot.allocated_bytes,
                    snapshot.logical_bytes,
                    snapshot.scanned_files,
                    snapshot.scanned_directories,
                )
            };
            normalize_hardlink_ownership(&run, &seen, std::slice::from_ref(&root));
            {
                let snapshot = run.snapshot.lock().unwrap();
                assert_eq!(
                    totals,
                    (
                        snapshot.allocated_bytes,
                        snapshot.logical_bytes,
                        snapshot.scanned_files,
                        snapshot.scanned_directories
                    )
                );
                assert!(snapshot
                    .entries
                    .iter()
                    .any(|row| row.path == string(&canonical)
                        && row.allocated_bytes == metadata.allocated
                        && row.logical_bytes == 12288));
                assert!(!snapshot
                    .entries
                    .iter()
                    .any(|row| row.path == string(&alias)));
                // Mirror final root-row publication after the forced job order.
                let root_row = snapshot
                    .entries
                    .iter()
                    .find(|row| row.path == string(&root))
                    .unwrap()
                    .clone();
                run.index
                    .lock()
                    .unwrap()
                    .insert(root_row.path.clone(), root_row);
            }
            run
        };
        let forward = measure_in_order(false);
        let backward = measure_in_order(true);
        let measurements = |run: &Run| {
            run.index
                .lock()
                .unwrap()
                .iter()
                .map(|(path, row)| {
                    (
                        path.clone(),
                        (
                            row.allocated_bytes,
                            row.logical_bytes,
                            row.file_count,
                            row.directory_count,
                        ),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(measurements(&forward), measurements(&backward));
        assert_eq!(
            forward
                .index
                .lock()
                .unwrap()
                .get(&string(&first))
                .unwrap()
                .logical_bytes,
            12288
        );
        assert_eq!(
            forward
                .index
                .lock()
                .unwrap()
                .get(&string(&second))
                .unwrap()
                .logical_bytes,
            0
        );
        for workers in [1, 4] {
            let run = fixture_run(&root);
            scan_roots_with_workers(run.clone(), vec![root.clone()], workers);
            assert_eq!(measurements(&run), measurements(&forward));
        }
        // A focused scan has its own identity scope and can attribute the alias.
        let focused = fixture_run(&second);
        scan_roots_with_workers(focused.clone(), vec![second.clone()], 1);
        assert_eq!(focused.snapshot.lock().unwrap().logical_bytes, 12288);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn hardlinked_symlinks_keep_deduplication_and_remain_out_of_large_file_samples() {
        use std::os::unix::fs::symlink;
        let root = fixture();
        let first = root.join("a-symlink");
        let second = root.join("z-symlink");
        symlink("unread-target", &second).unwrap();
        fs::hard_link(&second, &first).unwrap();
        let run = fixture_run(&root);
        scan_roots_with_workers(run.clone(), vec![root.clone()], 2);
        let snapshot = run.snapshot.lock().unwrap();
        assert_eq!(snapshot.logical_bytes, 16384 + "unread-target".len() as u64);
        assert!(!snapshot
            .entries
            .iter()
            .any(|row| row.path == string(&first) || row.path == string(&second)));
        drop(snapshot);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn version_three_shallow_cache_is_compatible_and_reports_missing_detail() {
        let root = fixture();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let key = cache_key(std::slice::from_ref(&root), true);
        let mut old = serde_json::to_value(cache_value(&key, &run)).unwrap();
        old.as_object_mut().unwrap().remove("index");
        old.as_object_mut().unwrap().remove("index_complete");
        old["snapshot"]["entries"]
            .as_array_mut()
            .unwrap()
            .retain(|entry| entry["path"] != string(&root.join("nested/child")));
        for field in [
            "sourceRoots",
            "viewPath",
            "viewDetailComplete",
            "indexPolicyVersion",
        ] {
            old["snapshot"].as_object_mut().unwrap().remove(field);
        }
        let path = root.join("old-cache.json");
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let restored = run_from_cache(read_cache_at(&path, &key, false).unwrap(), true);
        let view = snapshot_view(&restored, &string(&root.join("nested"))).unwrap();
        assert!(!view.view_detail_complete);
        assert_eq!(view.index_policy_version, 0);
        assert_eq!(view.logical_bytes, 16384);
        assert_eq!(
            view.updated_at_ms,
            run.snapshot.lock().unwrap().updated_at_ms
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn exact_cache_is_readable_while_other_scope_runs_and_cancelled_run_is_not_reused() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home().unwrap().join(format!(
            ".macdisk-cache-fixture-{}-{}",
            std::process::id(),
            now_ms()
        ));
        // This nonexistent path proves the exact-cache path does no metadata query.
        let cached_run = fixture_run(&root);
        let cached_id = unique_id(&cached_run, "cached");
        cached_run.snapshot.lock().unwrap().status = "complete".into();
        cached_run.snapshot.lock().unwrap().freshness = "verified".into();
        let other = fixture_run(&root.join("other"));
        let other_id = unique_id(&other, "active");
        let key = cache_key(std::slice::from_ref(&root), true);
        let previous_active;
        {
            let mut reg = registry().lock().unwrap();
            previous_active = reg.active.replace(other_id.clone());
            reg.runs.insert(other_id.clone(), other.clone());
            reg.cached
                .insert(key.clone(), cache_value(&key, &cached_run));
        }
        let hit = start_disk_scan_with_options(Some(string(&root)), false, true).unwrap();
        assert_eq!(hit.scan_id, cached_id);
        assert!(hit.cache_hit);
        assert_eq!(
            registry().lock().unwrap().active.as_deref(),
            Some(other_id.as_str())
        );
        assert!(!other.cancelled.load(Ordering::Relaxed));
        assert!(
            start_disk_scan_with_options(Some(string(&root.join("uncached"))), false, true)
                .unwrap_err()
                .contains("already running")
        );
        other.cancelled.store(true, Ordering::Relaxed);
        assert!(
            start_disk_scan_with_options(Some(string(&root.join("other"))), false, true)
                .unwrap_err()
                .contains("already running")
        );
        let mut reg = registry().lock().unwrap();
        reg.cached.remove(&key);
        reg.runs.remove(&cached_id);
        reg.runs.remove(&other_id);
        reg.active = previous_active;
    }
    #[test]
    fn checkpoint_roundtrip_preserves_last_good_and_generation_guards_publication() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let run = fixture_run(&root);
        let id = unique_id(&run, "persist");
        scan_roots(run.clone(), vec![root.clone()]);
        let key = cache_key(std::slice::from_ref(&root), true);
        let previous_active = {
            let mut reg = registry().lock().unwrap();
            reg.active.replace(id.clone())
        };
        write_cache(&key, &run, false);
        let good = read_cache(&key).unwrap();
        assert!(!good.index.is_empty());
        let good_time = good.snapshot.updated_at_ms;
        {
            let mut s = run.snapshot.lock().unwrap();
            s.status = "running".into();
            s.scanned_files += 10;
            s.updated_at_ms += 123;
        }
        write_cache(&key, &run, true);
        assert_eq!(read_cache(&key).unwrap().snapshot.scanned_files, 1);
        assert_eq!(read_cache(&key).unwrap().snapshot.updated_at_ms, good_time);
        let checkpoint = read_cache_at(&checkpoint_file(&key).unwrap(), &key, true).unwrap();
        assert_eq!(checkpoint.snapshot.status, "cancelled");
        assert!(!checkpoint.snapshot.coverage_complete);
        assert_eq!(checkpoint.snapshot.scanned_files, 11);
        assert_eq!(checkpoint.snapshot.updated_at_ms, good_time + 123);
        fs::remove_file(cache_file(&key).unwrap()).unwrap();
        assert_eq!(read_cache(&key).unwrap().snapshot.scanned_files, 11);
        // A cancelled or failed refresh cannot delete or replace last good.
        run.snapshot.lock().unwrap().status = "complete".into();
        run.snapshot.lock().unwrap().freshness = "verified".into();
        write_cache(&key, &run, false);
        let before = fs::read(cache_file(&key).unwrap()).unwrap();
        registry().lock().unwrap().active = Some("newer-generation".into());
        run.snapshot.lock().unwrap().scanned_files += 1;
        write_cache(&key, &run, false);
        write_cache(&key, &run, true);
        assert_eq!(fs::read(cache_file(&key).unwrap()).unwrap(), before);
        clear_active(&id);
        assert_eq!(
            registry().lock().unwrap().active.as_deref(),
            Some("newer-generation")
        );
        clear_active("newer-generation");
        assert!(registry().lock().unwrap().active.is_none());
        {
            let mut reg = registry().lock().unwrap();
            reg.cached.remove(&key);
            reg.active = previous_active;
        }
        let _ = fs::remove_file(cache_file(&key).unwrap());
        let _ = fs::remove_file(checkpoint_file(&key).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn directory_layer_keeps_descriptor_scope_after_ancestor_rename_and_symlink_replacement() {
        use std::os::unix::fs::symlink;
        let root = fixture();
        let outside = fixture();
        fs::write(outside.join("nested/child/data"), [9u8; 65536]).unwrap();
        fs::write(outside.join("nested/child/outside-only"), [9u8; 65536]).unwrap();
        let run = fixture_run(&root);
        let selected = root.join("nested/child");
        let mut reader = DirectoryFrame::open_layer(&selected, None).unwrap();
        // Deterministically replace an ancestor after its descriptor has opened.
        fs::rename(root.join("nested"), root.join("original-nested")).unwrap();
        symlink(outside.join("nested"), root.join("nested")).unwrap();
        let page = directory_page_from_reader(&run, &selected, None, 20, &mut reader).unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].name, "data");
        assert_eq!(page.entries[0].logical_bytes, Some(16384));
        // A child replaced with a symlink is inspected as a link inode, never
        // resolved to the outside file, even through the already-open reader.
        fs::remove_file(root.join("original-nested/child/data")).unwrap();
        symlink(
            outside.join("nested/child/data"),
            root.join("original-nested/child/data"),
        )
        .unwrap();
        let meta = reader.child_metadata(std::ffi::OsStr::new("data")).unwrap();
        assert!(meta.symlink);
        assert_ne!(meta.logical, 65536);
        assert!(DirectoryFrame::open_layer(&selected, None).is_err());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn recursive_missing_metadata_stays_relative_after_ancestor_replacement() {
        use std::os::unix::fs::symlink;
        for native in [false, true] {
            let root = fixture();
            let outside = fixture();
            fs::write(outside.join("nested/child/data"), [9u8; 65536]).unwrap();
            let selected = root.join("nested/child");
            let mut frame = DirectoryFrame::open(&selected, native).unwrap();
            let mut node = frame.next().unwrap().unwrap();
            // Exercise the fallback used by recursive traversal when a bulk
            // record omits required attributes, rather than the layer API.
            node.metadata = None;
            fs::rename(root.join("nested"), root.join("original-nested")).unwrap();
            symlink(outside.join("nested"), root.join("nested")).unwrap();
            assert_eq!(frame.node_metadata(&node).unwrap().logical, 16384);
            assert!(InventoryMeta::read(&node.path).is_err());
            fs::remove_dir_all(root).unwrap();
            fs::remove_dir_all(outside).unwrap();
        }
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn root_open_rejects_directory_replacement_after_initial_metadata_check() {
        for native in [false, true] {
            let root = fixture();
            let expected = InventoryMeta::read(&root).unwrap();
            let original = root.with_extension("original-root");
            fs::rename(&root, &original).unwrap();
            fs::create_dir(&root).unwrap();
            fs::write(root.join("replacement-only"), [9u8; 65536]).unwrap();
            // The former unchecked read-then-open sequence opens this different
            // real directory successfully; the producer's verified helper fails
            // deterministically before any root counters or layer can publish.
            assert!(DirectoryFrame::open(&root, native).is_ok());
            let error = DirectoryFrame::open_verified(&root, native, &expected, None)
                .err()
                .unwrap();
            assert!(error.to_string().contains("identity changed"));
            assert!(DirectoryFrame::open_verified(&original, native, &expected, None).is_ok());
            fs::remove_dir_all(root).unwrap();
            fs::remove_dir_all(original).unwrap();
        }
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn queued_scan_keeps_original_scope_after_root_rename_and_symlink_replacement() {
        use std::os::unix::fs::symlink;
        for native in [false, true] {
            let root = fixture();
            let outside = fixture();
            fs::write(outside.join("nested/child/data"), [9u8; 65536]).unwrap();
            fs::write(outside.join("nested/child/outside-only"), [9u8; 65536]).unwrap();
            let original = root.with_extension("anchored-original");
            let run = fixture_run(&root);
            let seen = Mutex::new(HardlinkOwners::new());
            let mut jobs = Vec::new();
            queue_root(&run, &root, &seen, 0, None, |job| {
                jobs.push(job);
                true
            });
            assert_eq!(jobs.len(), 1);
            // Jobs pin only the original root FD. No worker has opened or
            // pre-enumerated a child before this deterministic replacement.
            fs::rename(&root, &original).unwrap();
            symlink(&outside, &root).unwrap();
            for job in jobs {
                scan_queued_subtree(&run, &job, &root, &seen, native);
            }
            let snapshot = run.snapshot.lock().unwrap();
            assert_eq!(snapshot.logical_bytes, 16384);
            assert_eq!(snapshot.scanned_files, 1);
            assert_eq!(snapshot.scanned_directories, 3);
            assert_eq!(snapshot.issue_count, 0);
            assert!(!snapshot
                .entries
                .iter()
                .any(|row| row.name == "outside-only"));
            drop(snapshot);
            fs::remove_file(&root).unwrap();
            fs::remove_dir_all(original).unwrap();
            fs::remove_dir_all(outside).unwrap();
        }
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn queued_scan_rejects_child_symlink_or_inode_replacement_before_open() {
        use std::os::unix::fs::symlink;
        for native in [false, true] {
            for link in [false, true] {
                let root = fixture();
                let outside = fixture();
                let run = fixture_run(&root);
                let seen = Mutex::new(HardlinkOwners::new());
                let mut jobs = Vec::new();
                queue_root(&run, &root, &seen, 0, None, |job| {
                    jobs.push(job);
                    true
                });
                fs::rename(root.join("nested"), root.join("original-nested")).unwrap();
                if link {
                    symlink(outside.join("nested"), root.join("nested")).unwrap();
                } else {
                    fs::create_dir(root.join("nested")).unwrap();
                    fs::write(root.join("nested/replacement"), [9u8; 65536]).unwrap();
                }
                for job in jobs {
                    scan_queued_subtree(&run, &job, &root, &seen, native);
                }
                let snapshot = run.snapshot.lock().unwrap();
                assert_eq!(snapshot.logical_bytes, 0);
                assert_eq!(snapshot.scanned_files, 0);
                assert!(snapshot
                    .issues
                    .iter()
                    .any(|issue| issue.path == string(&root.join("nested"))
                        && issue.kind == "unreadable"));
                drop(snapshot);
                fs::remove_dir_all(root).unwrap();
                fs::remove_dir_all(outside).unwrap();
            }
        }
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn nested_directory_open_stays_relative_and_checks_enumerated_identity() {
        use std::os::unix::fs::symlink;
        for native in [false, true] {
            let root = fixture();
            let outside = fixture();
            fs::write(outside.join("nested/child/data"), [9u8; 65536]).unwrap();
            let selected = root.join("nested");
            let mut parent = DirectoryFrame::open(&selected, native).unwrap();
            let node = parent.next().unwrap().unwrap();
            let expected = parent.node_metadata(&node).unwrap();
            fs::rename(&selected, root.join("original-nested")).unwrap();
            symlink(outside.join("nested"), &selected).unwrap();
            let mut child = parent.open_child(&node.path, native, &expected).unwrap();
            let payload = child.next().unwrap().unwrap();
            assert_eq!(child.node_metadata(&payload).unwrap().logical, 16384);
            // Replacement of the direct child is rejected even through the
            // trusted descriptor; a directory with a different inode is unsafe.
            fs::rename(
                root.join("original-nested/child"),
                root.join("original-nested/original-child"),
            )
            .unwrap();
            fs::create_dir(root.join("original-nested/child")).unwrap();
            assert!(parent.open_child(&node.path, native, &expected).is_err());
            fs::remove_dir(root.join("original-nested/child")).unwrap();
            symlink(
                outside.join("nested/child"),
                root.join("original-nested/child"),
            )
            .unwrap();
            assert!(parent.open_child(&node.path, native, &expected).is_err());
            fs::remove_dir_all(root).unwrap();
            fs::remove_dir_all(outside).unwrap();
        }
    }
    #[test]
    fn durable_directory_layer_restores_missing_index_without_live_paths_or_workers() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        fs::hard_link(root.join("nested/child/data"), root.join("alias")).unwrap();
        fs::create_dir_all(root.join("nested/child/second/third")).unwrap();
        fs::write(root.join("nested/child/second/third/payload"), [3u8; 4096]).unwrap();
        let run = fixture_run(&root);
        let id = unique_id(&run, "durable-directory-view");
        let roots = vec![root.clone()];
        let key = cache_key(&roots, true);
        let db = cache_file(&key).unwrap().with_extension("index.sqlite");
        let mut session = incremental::Session::begin_audit(
            &db,
            &format!("{INDEX_POLICY_VERSION}\n{key}"),
            &roots,
            true,
            128 * MIB,
            false,
        )
        .unwrap();
        *run.recorder.lock().unwrap() = Some(session.recorder());
        scan_roots(run.clone(), roots);
        *run.recorder.lock().unwrap() = None;
        assert!(session
            .finish_audit(&run)
            .unwrap()
            .unwrap()
            .persistence_error
            .is_none());
        let target = root.join("nested");
        let expected = snapshot_view(&run, &string(&target)).unwrap();
        assert_eq!(
            expected.logical_bytes, 4096,
            "the root alias owns the linked file's bytes"
        );
        run.index.lock().unwrap().clear();
        run.snapshot
            .lock()
            .unwrap()
            .entries
            .retain(|row| row.path == string(&root));
        fs::remove_dir_all(&root).unwrap();
        let active_before = {
            let mut reg = registry().lock().unwrap();
            let active = reg.active.clone();
            reg.runs.insert(id.clone(), run.clone());
            active
        };
        let restored = get_disk_scan_view(id.clone(), string(&target)).unwrap();
        assert_eq!(
            (
                restored.allocated_bytes,
                restored.logical_bytes,
                restored.scanned_files,
                restored.scanned_directories
            ),
            (
                expected.allocated_bytes,
                expected.logical_bytes,
                expected.scanned_files,
                expected.scanned_directories
            )
        );
        assert!(restored.view_detail_complete && restored.cache_hit);
        assert!(restored
            .treemap_entries
            .iter()
            .any(|row| row.path == string(&target.join("child/second/third"))));
        assert_eq!(
            serde_json::to_value(&restored.treemap_entries).unwrap(),
            serde_json::to_value(&expected.treemap_entries).unwrap()
        );
        assert_eq!(restored.scan_id, id);
        assert!(run.index.lock().unwrap().is_empty());
        assert_eq!(registry().lock().unwrap().active, active_before);
        assert!(get_disk_scan_view(id.clone(), string(&root.join("../outside"))).is_err());
        {
            let connection = rusqlite::Connection::open(&db).unwrap();
            connection
                .execute(
                    "UPDATE metadata SET value='different-generation' WHERE key='generation'",
                    [],
                )
                .unwrap();
        }
        assert!(get_disk_scan_view(id.clone(), string(&target))
            .unwrap_err()
            .starts_with("not-indexed:"));
        registry().lock().unwrap().runs.remove(&id);
        fs::remove_file(db).unwrap();
    }

    #[test]
    fn projected_deep_view_uses_sqlite_without_loading_omitted_resident_rows() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let branch = root.join("nested/child/third");
        let candidates: Vec<_> = (0..8)
            .map(|id| branch.join(format!("selected-{id}")))
            .collect();
        let excluded = branch.join("recorded-exclusion");
        fs::create_dir_all(&excluded).unwrap();
        for target in &candidates {
            fs::create_dir_all(target.join("a/b")).unwrap();
            fs::write(target.join("a/b/treemap-sample"), vec![3u8; 24_576]).unwrap();
            fs::write(target.join("direct-sample"), vec![6u8; 8192]).unwrap();
        }
        let run = fixture_run(&root);
        let id = unique_id(&run, "projected-sqlite-view");
        let roots = vec![root.clone()];
        let key = cache_key(&roots, true);
        let path = cache_file(&key).unwrap();
        let db = path.with_extension("index.sqlite");
        let mut session = incremental::Session::begin_audit(
            &db,
            &format!("{INDEX_POLICY_VERSION}\n{key}"),
            &roots,
            true,
            128 * MIB,
            false,
        )
        .unwrap();
        *run.recorder.lock().unwrap() = Some(session.recorder());
        scan_roots(run.clone(), roots);
        *run.recorder.lock().unwrap() = None;
        assert!(session
            .finish_audit(&run)
            .unwrap()
            .unwrap()
            .persistence_error
            .is_none());
        drop(session);
        let mut cache = cache_value(&key, &run);
        let excluded_request = string(&excluded);
        for target in &candidates {
            let request = string(target);
            assert!(cache.index.remove(&request).is_some());
            assert!(!cache.snapshot.entries.iter().any(|row| row.path == request));
        }
        assert!(cache.index.remove(&excluded_request).is_some());
        cache.index_complete = false;
        issue(
            &mut cache.snapshot,
            &excluded,
            "unreadable",
            "fixture exclusion".into(),
        );
        let data = cache_bytes(&mut cache, MAX_CACHE_FILE_BYTES).unwrap();
        let header_end = 12 + u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let with_header = |edit: fn(&mut serde_json::Value)| {
            let mut header = serde_json::from_slice(&data[12..header_end]).unwrap();
            edit(&mut header);
            let bytes = serde_json::to_vec(&header).unwrap();
            [
                &data[..8],
                &(bytes.len() as u32).to_le_bytes(),
                &bytes,
                &data[header_end..],
            ]
            .concat()
        };
        let reopen = |input: &[u8]| {
            fs::write(&path, input).unwrap();
            let run =
                run_from_reopened_cache(read_reopened_cache_at(&path, &key, false).unwrap(), true);
            assert_eq!(lazy_index_state(&run), LazyIndexState::Pending);
            registry()
                .lock()
                .unwrap()
                .runs
                .insert(id.clone(), run.clone());
            run
        };
        // No live source paths are used. The old projected header has the
        // same CUBC rows and SQLite store but no negative lookup proof.
        fs::remove_dir_all(&root).unwrap();
        let probe = reopen(&data);
        let target = candidates
            .iter()
            .find(|target| lazy_snapshot_must_fall_back(&probe, target).unwrap())
            .expect("an omitted target with a negative membership proof");
        let request = string(target);
        let sampled_file = target.join("a/b/treemap-sample");
        let direct_file = target.join("direct-sample");
        let old_data = with_header(|header| {
            header
                .as_object_mut()
                .unwrap()
                .remove("navigation_absence_v1");
        });
        let old = reopen(&old_data);
        let expected = get_disk_scan_view(id.clone(), request.clone()).unwrap();
        assert_eq!(lazy_index_state(&old), LazyIndexState::Loaded);
        assert!(old.index.lock().unwrap().adjacency.get().is_some());
        assert!(expected.view_detail_complete && expected.cache_hit);
        assert!(expected
            .entries
            .iter()
            .any(|row| row.path == string(&direct_file)));
        assert!(expected
            .treemap_entries
            .iter()
            .any(|row| row.path == string(&sampled_file)));

        let reopened = reopen(&data);
        assert!(get_disk_scan_view(id.clone(), string(&root.join("nested/../outside"))).is_err());
        assert!(get_disk_scan_view(id.clone(), "/outside-source".into()).is_err());
        let actual = get_disk_scan_view(id.clone(), request.clone()).unwrap();
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Pending);
        assert!(reopened.index.lock().unwrap().is_empty());
        assert!(reopened.index.lock().unwrap().adjacency.get().is_none());
        let comparable = |mut view: DiskScan| {
            view.cache_age_ms = 0;
            assert!(view
                .entries
                .windows(2)
                .all(|rows| rows[0].allocated_bytes >= rows[1].allocated_bytes));
            // HashMap iteration does not define the order of allocation ties.
            view.entries.sort_by(|a, b| {
                b.allocated_bytes
                    .cmp(&a.allocated_bytes)
                    .then(a.path.cmp(&b.path))
            });
            serde_json::to_value(view).unwrap()
        };
        assert_eq!(comparable(actual), comparable(expected.clone()));

        // A retained/shallow summary (with a valid SQLite store available)
        // still takes the resident path, rather than letting SQLite fill in
        // omitted optional display rows.
        let reopened = reopen(&data);
        let resident = get_disk_scan_view(id.clone(), string(&root)).unwrap();
        assert!(resident.view_detail_complete);
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Loaded);

        // Even when the packed rows already fail their checksum, a valid
        // indexed fallback remains available without touching that table.
        let mut corrupt_packed = data.clone();
        corrupt_packed[header_end + 4..header_end + 8].fill(0xff);
        let reopened = reopen(&corrupt_packed);
        let actual = get_disk_scan_view(id.clone(), request.clone()).unwrap();
        assert_eq!(comparable(actual), comparable(expected.clone()));
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Pending);
        let view = get_disk_scan_view(id.clone(), string(&root)).unwrap();
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Invalid);
        assert!(view.cache_hit);

        // A recorded exclusion is not "not-indexed" and still wins over
        // SQLite even if it contains a directory at that path.
        let reopened = reopen(&data);
        assert_eq!(
            get_disk_scan_view(id.clone(), excluded_request).unwrap_err(),
            "unreadable: fixture exclusion"
        );
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Loaded);

        // Corrupting only the optional proof preserves the old lazy load
        // followed by the existing SQLite fallback.
        let corrupt_proof = with_header(|header| {
            let encoded = header["navigation_absence_v1"].as_str().unwrap();
            let replace = if encoded.starts_with('0') { "1" } else { "0" };
            header["navigation_absence_v1"] = format!("{replace}{}", &encoded[1..]).into();
        });
        let reopened = reopen(&corrupt_proof);
        let actual = get_disk_scan_view(id.clone(), request.clone()).unwrap();
        assert_eq!(comparable(actual), comparable(expected));
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Loaded);

        // An incompatible generation and an absent database both retain
        // the previously observable resident fallback.
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute(
                "UPDATE metadata SET value='different-generation' WHERE key='generation'",
                [],
            )
            .unwrap();
        drop(connection);
        for no_database in [false, true] {
            if no_database {
                fs::remove_file(&db).unwrap();
            }
            let reopened = reopen(&data);
            assert!(get_disk_scan_view(id.clone(), request.clone())
                .unwrap_err()
                .starts_with("not-indexed:"));
            assert_eq!(lazy_index_state(&reopened), LazyIndexState::Loaded);
        }
        registry().lock().unwrap().runs.remove(&id);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn cache_tiers_retain_different_amounts_of_the_same_deep_working_set() {
        let root = Path::new("/tier-fixture");
        let working_set: Vec<_> = (0..50_000)
            .map(|n| {
                root.join("one/two")
                    .join(format!("{n:05}-{}", "long-name-".repeat(40)))
            })
            .collect();
        let retained: Vec<_> = [64, 256, 512, 1024]
            .into_iter()
            .map(|tier| {
                let mut budget = IndexBudget {
                    policy: cache_policy(tier),
                    ..IndexBudget::default()
                };
                working_set
                    .iter()
                    .filter(|path| budget.retain(path, root, false))
                    .count()
            })
            .collect();
        assert!(
            retained[0] > 0
                && retained[0] < retained[1]
                && retained[1] < retained[2]
                && retained[3] == retained[2]
        );
        assert!(FileDetails::limits(64).0 < FileDetails::limits(256).0);
        assert!(FileDetails::limits(256).0 < FileDetails::limits(512).0);
        assert_eq!(FileDetails::limits(1024), FileDetails::limits(512));
    }
    #[test]
    fn foreground_open_never_reuses_a_disposable_background_worker() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home()
            .unwrap()
            .join(format!("background-open-{}", now_ms()));
        let key = cache_key(std::slice::from_ref(&root), true);
        let cached = fixture_run(&root);
        let old = unique_id(&cached, "published");
        {
            let mut snapshot = cached.snapshot.lock().unwrap();
            snapshot.status = "complete".into();
            snapshot.freshness = "verified".into();
        }
        let mut worker = fixture_run(&root);
        Arc::get_mut(&mut worker).unwrap().compact = compact_tree::State::new(Some(&old), false);
        let pending = unique_id(&worker, "disposable");
        let previous = {
            let mut reg = registry().lock().unwrap();
            reg.cached.insert(key.clone(), cache_value(&key, &cached));
            reg.runs.insert(pending.clone(), worker.clone());
            reg.active.replace(pending.clone())
        };
        let opened = start_disk_scan_with_options(Some(string(&root)), false, true).unwrap();
        assert_eq!(opened.scan_id, old);
        worker.snapshot.lock().unwrap().status = "cancelled".into();
        finish_run(&key, &worker);
        assert!(source_run(&pending).is_err());
        assert_eq!(get_disk_scan(opened.scan_id).unwrap().status, "complete");
        let mut reg = registry().lock().unwrap();
        reg.active = previous;
        reg.runs.remove(&old);
        reg.cached.remove(&key);
    }

    #[test]
    fn cache_only_scope_lookup_has_no_worker_side_effects_on_miss_or_hit() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home().unwrap().join(format!(
            ".macdisk-cache-only-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let selected = root.join("never-created");
        let key = cache_key(std::slice::from_ref(&selected), true);
        let active = fixture_run(&root.join("other-active"));
        let active_id = unique_id(&active, "cache-only-worker");
        let previous_active = {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert(active_id.clone(), active.clone());
            reg.active.replace(active_id.clone())
        };
        let before_count = registry().lock().unwrap().runs.len();
        assert!(get_cached_disk_scan(Some(string(&selected)), true, None)
            .unwrap()
            .is_none());
        assert_eq!(registry().lock().unwrap().runs.len(), before_count);
        assert_eq!(
            registry().lock().unwrap().active.as_deref(),
            Some(active_id.as_str())
        );
        assert!(!active.cancelled.load(Ordering::Relaxed));
        assert!(!active.finalized.load(Ordering::Relaxed));
        let cached = fixture_run(&selected);
        let cached_id = unique_id(&cached, "cache-only-exact");
        cached.snapshot.lock().unwrap().status = "complete".into();
        cached.snapshot.lock().unwrap().freshness = "verified".into();
        cached.index_complete.store(true, Ordering::Relaxed);
        registry()
            .lock()
            .unwrap()
            .cached
            .insert(key.clone(), cache_value(&key, &cached));
        let displayed = fixture_run(&root.join("displayed"));
        displayed.snapshot.lock().unwrap().status = "complete".into();
        displayed.snapshot.lock().unwrap().freshness = "verified".into();
        let displayed_id = unique_id(&displayed, "cache-only-displayed");
        {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert(displayed_id.clone(), displayed.clone());
            for n in reg.runs.len()..MAX_RESIDENT_RUNS {
                let filler = fixture_run(&root.join(format!("cache-only-filler-{n}")));
                filler.snapshot.lock().unwrap().status = "complete".into();
                filler.snapshot.lock().unwrap().freshness = "verified".into();
                let id = unique_id(&filler, &format!("cache-only-filler-{n}"));
                reg.runs.insert(id, filler);
            }
        }
        let hit = get_cached_disk_scan(Some(string(&selected)), true, Some(displayed_id.clone()))
            .unwrap()
            .unwrap();
        assert_eq!(hit.scan_id, cached_id);
        assert!(hit.cache_hit);
        assert_eq!(hit.roots, vec![string(&selected)]);
        assert!(Arc::ptr_eq(&source_run(&displayed_id).unwrap(), &displayed));
        assert!(registry().lock().unwrap().runs.len() <= MAX_RESIDENT_RUNS);
        assert_eq!(
            registry().lock().unwrap().active.as_deref(),
            Some(active_id.as_str())
        );
        assert!(!active.cancelled.load(Ordering::Relaxed));
        // A registry exact hit is also read-only and does not finalize a worker.
        let active_hit = get_cached_disk_scan(Some(string(&root.join("other-active"))), true, None)
            .unwrap()
            .unwrap();
        assert_eq!(active_hit.scan_id, active_id);
        assert_eq!(active_hit.status, "running");
        assert!(!active.finalized.load(Ordering::Relaxed));
        let mut reg = registry().lock().unwrap();
        reg.active = previous_active;
        reg.runs.remove(&active_id);
        reg.runs.remove(&cached_id);
        reg.runs.remove(&displayed_id);
        reg.cached.remove(&key);
    }
    #[test]
    fn current_directory_pages_cover_all_files_without_recursive_inventory_or_cache_growth() {
        let root = fixture();
        for n in 0..1103 {
            fs::write(root.join(format!("file-{n:04}")), [1u8; 8]).unwrap();
        }
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        // Reproduce a shallow old cache that knows the selected scope total but
        // does not know a child's recursive summary.
        run.index
            .lock()
            .unwrap()
            .retain(|path, _| path == &string(&root));
        run.snapshot
            .lock()
            .unwrap()
            .entries
            .retain(|e| e.path == string(&root) || e.kind == "file");
        let before = serde_json::to_vec(&cache_value("fixture", &run)).unwrap();
        let mut cursor = None;
        let mut found = Vec::new();
        loop {
            let page = directory_page(&run, &string(&root), cursor.as_deref(), 5000).unwrap();
            assert!(page.entries.len() <= MAX_DIRECTORY_PAGE);
            found.extend(page.entries);
            if !page.has_more {
                assert!(page.next_after_path.is_none());
                break;
            }
            cursor = page.next_after_path;
        }
        assert_eq!(found.len(), 1104);
        assert_eq!(found.iter().filter(|e| e.kind == "file").count(), 1103);
        assert_eq!(
            found.iter().map(|e| &e.path).collect::<HashSet<_>>().len(),
            1104
        );
        let unknown = found.iter().find(|e| e.name == "nested").unwrap();
        assert_eq!(unknown.measurement, "unknown");
        assert!(unknown.allocated_bytes.is_none());
        assert!(!unknown.complete);
        assert!(found
            .iter()
            .filter(|e| e.kind == "file")
            .all(|e| e.logical_bytes == Some(8)));
        assert_eq!(
            before,
            serde_json::to_vec(&cache_value("fixture", &run)).unwrap()
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn layer_file_identities_allow_hardlink_dedup_and_snapshot_totals_remain_conserved() {
        let root = fixture();
        fs::write(root.join("original"), [1u8; 32768]).unwrap();
        fs::hard_link(root.join("original"), root.join("alias")).unwrap();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let page = directory_page(&run, &string(&root), None, 500).unwrap();
        let mut inodes = HashSet::new();
        let mut bytes = allocated(&fs::symlink_metadata(&root).unwrap());
        let mut logical = 0;
        for item in &page.entries {
            if let Some(identity) = &item.hard_link_identity {
                if !inodes.insert(identity.clone()) {
                    continue;
                }
            }
            bytes += item.allocated_bytes.unwrap();
            logical += item.logical_bytes.unwrap();
        }
        let snapshot = run.snapshot.lock().unwrap();
        assert_eq!(logical, snapshot.logical_bytes);
        assert_eq!(bytes, snapshot.allocated_bytes);
        assert_eq!(snapshot.scanned_files, 3);
        assert_eq!(inodes.len(), 1);
        drop(snapshot);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn layer_listing_rejects_traversal_symlinks_cloud_and_protected_scopes() {
        use std::os::unix::fs::symlink;
        let root = fixture();
        symlink(root.join("nested"), root.join("link")).unwrap();
        let run = fixture_run(&root);
        assert!(directory_page(&run, &string(&root.join("../escape")), None, 20).is_err());
        assert!(directory_page(&run, "/outside-source", None, 20)
            .unwrap_err()
            .contains("outside"));
        assert!(
            directory_page(&run, &string(&root.join("link/child")), None, 20)
                .unwrap_err()
                .contains("symbolic")
        );
        assert!(directory_page(
            &run,
            &string(&root.join("Library/CloudStorage/does-not-exist")),
            None,
            20
        )
        .unwrap_err()
        .starts_with("cloud-excluded:"));
        assert!(
            directory_page(&run, &string(&root), Some("/outside-cursor"), 20)
                .unwrap_err()
                .contains("cursor")
        );
        let page = directory_page(&run, &string(&root), None, 20).unwrap();
        let link = page.entries.iter().find(|e| e.name == "link").unwrap();
        assert_eq!(link.kind, "symlink");
        assert!(link.allocated_bytes.is_none());
        let protected_root = home().unwrap();
        let mut basic = fixture_run(&protected_root);
        Arc::get_mut(&mut basic).unwrap().allow_protected = false;
        assert!(directory_page(
            &basic,
            &string(&protected_root.join("Documents/nonexistent-fixture")),
            None,
            20
        )
        .unwrap_err()
        .starts_with("permission-required:"));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn shallow_index_reserve_survives_exhausted_deep_directory_budget() {
        let root = fixture();
        let run = fixture_run(&root);
        run.index_budget.lock().unwrap().general.rows = usize::MAX;
        scan_roots(run.clone(), vec![root.clone()]);
        assert!(run
            .index
            .lock()
            .unwrap()
            .contains_key(&string(&root.join("nested/child"))));
        assert_eq!(run.snapshot.lock().unwrap().logical_bytes, 16384);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn inspect_reuses_exact_cache_without_path_io_and_keeps_other_active_scan() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home().unwrap().join(format!(
            ".macdisk-inspect-cache-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let selected = root.join("missing-on-disk");
        let source = fixture_run(&root);
        let source_id = unique_id(&source, "inspect-source");
        source.snapshot.lock().unwrap().status = "complete".into();
        source.snapshot.lock().unwrap().freshness = "verified".into();
        let exact = fixture_run(&selected);
        let exact_id = unique_id(&exact, "inspect-exact");
        {
            let mut snapshot = exact.snapshot.lock().unwrap();
            snapshot.status = "complete".into();
            snapshot.freshness = "verified".into();
        }
        // Deeper summaries were truncated. Reuse this exact scope anyway.
        assert!(!exact.index_complete.load(Ordering::Relaxed));
        let key = cache_key(std::slice::from_ref(&selected), true);
        let active = fixture_run(&root.join("unrelated"));
        let active_id = unique_id(&active, "inspect-other-worker");
        let previous_active = {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert(source_id.clone(), source.clone());
            reg.runs.insert(active_id.clone(), active.clone());
            reg.cached.insert(key.clone(), cache_value(&key, &exact));
            reg.active.replace(active_id.clone())
        };
        let response = inspect_disk_directory(source_id.clone(), string(&selected)).unwrap();
        assert!(response.cache_hit);
        assert_eq!(response.scan_id, exact_id);
        assert_eq!(response.roots, vec![string(&selected)]);
        assert_eq!(response.source_scan_id.as_deref(), Some(source_id.as_str()));
        assert!(inspect_disk_directory(
            source_id.clone(),
            string(&root.join("another-missing-scope"))
        )
        .unwrap_err()
        .contains("Cannot inspect directory"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::create_dir(&root).unwrap();
            let replaced = root.join("replaced-by-link");
            symlink(&root, &replaced).unwrap();
            let error = inspect_disk_directory(source_id.clone(), string(&replaced)).unwrap_err();
            assert!(error.contains("symbolic links"));
            assert!(!error.contains("already running"));
            fs::remove_dir_all(&root).unwrap();
        }
        assert!(!active.cancelled.load(Ordering::Relaxed));
        assert_eq!(
            registry().lock().unwrap().active.as_deref(),
            Some(active_id.as_str())
        );
        let mut reg = registry().lock().unwrap();
        reg.active = previous_active;
        for id in [source_id, active_id, exact_id] {
            reg.runs.remove(&id);
        }
        reg.cached.remove(&key);
    }
    #[test]
    fn inspect_missing_index_scans_only_selected_owned_scope_and_reuses_result() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home().unwrap().join(format!(
            ".macdisk-inspect-scope-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let selected = root.join("selected");
        fs::create_dir_all(selected.join("deep")).unwrap();
        fs::create_dir_all(root.join("unrelated")).unwrap();
        fs::write(selected.join("deep/only-file"), [1u8; 4096]).unwrap();
        fs::write(root.join("unrelated/not-selected"), [1u8; 32768]).unwrap();
        let source = fixture_run(&root);
        let source_id = unique_id(&source, "inspect-owned-source");
        source.snapshot.lock().unwrap().status = "complete".into();
        source.snapshot.lock().unwrap().freshness = "verified".into();
        let previous_active = {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert(source_id.clone(), source.clone());
            reg.active.take()
        };
        let response = inspect_disk_directory(source_id.clone(), string(&selected)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let finished = loop {
            let current = get_disk_scan(response.scan_id.clone()).unwrap();
            if current.status != "running" {
                break current;
            }
            assert!(Instant::now() < deadline, "owned scope scan timed out");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(finished.status, "complete");
        assert_eq!(finished.roots, vec![string(&selected)]);
        assert_eq!(finished.scanned_files, 1);
        assert_eq!(finished.logical_bytes, 4096);
        assert_eq!(finished.source_scan_id.as_deref(), Some(source_id.as_str()));
        let reused = inspect_disk_directory(source_id.clone(), string(&selected)).unwrap();
        assert_eq!(reused.scan_id, finished.scan_id);
        assert!(reused.cache_hit);
        let key = cache_key(std::slice::from_ref(&selected), true);
        {
            let mut reg = registry().lock().unwrap();
            reg.active = previous_active;
            reg.runs.remove(&source_id);
            reg.runs.remove(&finished.scan_id);
            reg.cached.remove(&key);
        }
        let _ = fs::remove_file(cache_file(&key).unwrap());
        let _ = fs::remove_file(checkpoint_file(&key).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn inspect_prefers_durable_last_good_over_newer_partial_cancelled_or_updating_exact() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home().unwrap().join(format!(
            ".macdisk-inspect-last-good-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let selected = root.join("never-created");
        let key = cache_key(std::slice::from_ref(&selected), true);
        let source = fixture_run(&root);
        let source_id = unique_id(&source, "inspect-last-good-source");
        source.snapshot.lock().unwrap().status = "complete".into();
        source.snapshot.lock().unwrap().freshness = "verified".into();
        let complete = fixture_run(&selected);
        let complete_id = unique_id(&complete, "inspect-last-good-complete");
        {
            let mut good = complete.snapshot.lock().unwrap();
            good.status = "complete".into();
            good.freshness = "verified".into();
            good.updated_at_ms = 1;
            good.index_policy_version = 0;
            good.scanned_directories = 1;
            let mut root_row = new_entry(&selected, true);
            root_row.directory_count = 1;
            root_row.complete = true;
            good.entries.push(root_row);
        }
        let file = cache_file(&key).unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            serde_json::to_vec(&cache_value(&key, &complete)).unwrap(),
        )
        .unwrap();
        let cancelled = fixture_run(&selected);
        let cancelled_id = unique_id(&cancelled, "inspect-last-good-cancelled");
        cancelled.snapshot.lock().unwrap().status = "cancelled".into();
        cancelled.cancelled.store(true, Ordering::Relaxed);
        let gap = fixture_run(&selected);
        let gap_id = unique_id(&gap, "inspect-last-good-gap");
        {
            let mut snapshot = gap.snapshot.lock().unwrap();
            snapshot.status = "complete".into();
            snapshot.freshness = "partial".into();
            snapshot.updated_at_ms = u64::MAX;
        }
        let active = fixture_run(&root.join("unrelated-worker"));
        let active_id = unique_id(&active, "inspect-last-good-active");
        let previous_active = {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert(source_id.clone(), source.clone());
            reg.runs.insert(cancelled_id.clone(), cancelled);
            reg.runs.insert(gap_id.clone(), gap.clone());
            reg.runs.insert(active_id.clone(), active.clone());
            reg.active.replace(active_id.clone())
        };
        let back = get_cached_disk_scan(Some(string(&selected)), true, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            back.scan_id, gap_id,
            "Display-only lookup may explicitly show a partial result"
        );
        let response = inspect_disk_directory(source_id.clone(), string(&selected)).unwrap();
        assert_eq!(response.scan_id, complete_id);
        assert!(response.cache_hit);
        assert_eq!(response.status, "complete");
        assert_eq!(response.index_policy_version, 0);
        assert_eq!(
            registry().lock().unwrap().active.as_deref(),
            Some(active_id.as_str())
        );
        assert!(!active.cancelled.load(Ordering::Relaxed));
        gap.snapshot.lock().unwrap().freshness = "updating".into();
        let again = inspect_disk_directory(source_id.clone(), string(&selected)).unwrap();
        assert_eq!(again.scan_id, complete_id);
        {
            let mut reg = registry().lock().unwrap();
            reg.active = previous_active;
            for id in [source_id, active_id, cancelled_id, gap_id, complete_id] {
                reg.runs.remove(&id);
            }
        }
        fs::remove_file(file).unwrap();
    }
    #[test]
    fn legacy_exact_scope_with_missing_current_layer_migrates_only_when_selected_as_child() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home().unwrap().join(format!(
            ".macdisk-policy-migration-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let selected = root.join("selected");
        fs::create_dir_all(selected.join("known-missing-child")).unwrap();
        fs::write(selected.join("known-missing-child/data"), [1u8; 4096]).unwrap();
        let source = fixture_run(&root);
        let source_id = unique_id(&source, "policy-parent");
        source.snapshot.lock().unwrap().status = "complete".into();
        source.snapshot.lock().unwrap().freshness = "verified".into();
        let legacy = fixture_run(&selected);
        let legacy_id = unique_id(&legacy, "policy-legacy-exact");
        let key = cache_key(std::slice::from_ref(&selected), true);
        {
            let mut old = legacy.snapshot.lock().unwrap();
            old.status = "complete".into();
            old.freshness = "verified".into();
            old.index_policy_version = 0;
            old.scanned_directories = 2;
            let mut row = new_entry(&selected, true);
            row.directory_count = 2;
            row.complete = true;
            old.entries.push(row);
        }
        let (previous_active, previous_runs) = {
            let mut reg = registry().lock().unwrap();
            let previous_runs = std::mem::take(&mut reg.runs);
            reg.runs.insert(source_id.clone(), source.clone());
            reg.runs.insert(legacy_id.clone(), legacy.clone());
            (reg.active.take(), previous_runs)
        };
        assert!(
            !snapshot_view(&legacy, &string(&selected))
                .unwrap()
                .view_detail_complete
        );
        let same_scope = inspect_disk_directory(legacy_id.clone(), string(&selected)).unwrap();
        assert_eq!(same_scope.scan_id, legacy_id);
        assert_eq!(same_scope.index_policy_version, 0);
        assert!(registry().lock().unwrap().active.is_none());
        let file = cache_file(&key).unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            serde_json::to_vec(&cache_value(&key, &legacy)).unwrap(),
        )
        .unwrap();
        let other = fixture_run(&root.join("other-active"));
        let other_id = unique_id(&other, "policy-other-worker");
        {
            let mut reg = registry().lock().unwrap();
            reg.runs.remove(&legacy_id);
            reg.runs.insert(other_id.clone(), other.clone());
            for n in 0..2 {
                let filler = fixture_run(&root.join(format!("unrelated-{n}")));
                filler.snapshot.lock().unwrap().status = "complete".into();
                filler.snapshot.lock().unwrap().freshness = "verified".into();
                let id = unique_id(&filler, &format!("policy-filler-{n}"));
                reg.runs.insert(id, filler);
            }
            reg.active = Some(other_id.clone());
            assert_eq!(reg.runs.len(), MAX_RESIDENT_RUNS);
        }
        let busy = inspect_disk_directory(source_id.clone(), string(&selected)).unwrap_err();
        assert!(busy.contains("already running"));
        assert!(!other.cancelled.load(Ordering::Relaxed));
        {
            let mut reg = registry().lock().unwrap();
            assert!(reg.runs.contains_key(&source_id));
            assert!(reg.runs.contains_key(&legacy_id));
            assert!(reg.runs.len() <= MAX_RESIDENT_RUNS);
            assert_eq!(reg.active.as_deref(), Some(other_id.as_str()));
            // Simulate returning after the caller stopped the unrelated worker.
            reg.active = None;
            reg.runs.remove(&other_id);
        }
        let response = inspect_disk_directory(source_id.clone(), string(&selected)).unwrap();
        assert_ne!(response.scan_id, legacy_id);
        let deadline = Instant::now() + Duration::from_secs(5);
        let finished = loop {
            let current = get_disk_scan(response.scan_id.clone()).unwrap();
            if current.status != "running" {
                break current;
            }
            assert!(Instant::now() < deadline, "owned scope upgrade timed out");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(finished.status, "complete");
        assert_eq!(finished.roots, vec![string(&selected)]);
        assert_eq!(finished.index_policy_version, INDEX_POLICY_VERSION);
        assert_eq!(finished.scanned_files, 1);
        // A second request that observed legacy just before this completion
        // cannot start a redundant upgrade of the same exact scope.
        let stale_upgrade =
            start_disk_scan_impl(Some(string(&selected)), true, true, Some(&source_id)).unwrap();
        assert_eq!(stale_upgrade.scan_id, finished.scan_id);
        assert!(stale_upgrade.cache_hit);
        assert!(registry().lock().unwrap().active.is_none());
        assert!(
            get_disk_scan_view(finished.scan_id.clone(), string(&selected))
                .unwrap()
                .view_detail_complete
        );
        {
            let mut reg = registry().lock().unwrap();
            reg.runs.remove(&legacy_id);
            reg.runs.remove(&finished.scan_id);
        }
        let restored = inspect_disk_directory(source_id.clone(), string(&selected)).unwrap();
        assert_eq!(restored.scan_id, finished.scan_id);
        assert_eq!(restored.index_policy_version, INDEX_POLICY_VERSION);
        assert!(restored.cache_hit);
        {
            let mut reg = registry().lock().unwrap();
            reg.active = previous_active;
            reg.runs = previous_runs;
            reg.cached.remove(&key);
        }
        let _ = fs::remove_file(cache_file(&key).unwrap());
        let _ = fs::remove_file(checkpoint_file(&key).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn index_limit_preserves_exact_totals_and_marks_only_affected_layer_incomplete() {
        let root = fixture();
        fs::create_dir(root.join("nested/child/deepest")).unwrap();
        fs::create_dir_all(root.join("other/deep")).unwrap();
        let run = fixture_run(&root);
        run.index_budget.lock().unwrap().general.rows = usize::MAX;
        {
            let mut budget = run.index_budget.lock().unwrap();
            budget.shallow.rows = RESERVED_SHALLOW_DIRECTORIES;
            budget.direct.rows = RESERVED_DIRECT_DIRECTORIES;
        }
        scan_roots(run.clone(), vec![root.clone()]);
        let s = run.snapshot.lock().unwrap();
        assert_eq!(s.status, "complete");
        assert!(s.coverage_complete);
        assert!(s.issues.iter().any(|i| i.kind == "index-limit"));
        assert!(!run.index_complete.load(Ordering::Relaxed));
        assert_eq!(s.scanned_files, 1);
        assert_eq!(s.logical_bytes, 16384);
        assert_eq!(
            s.entries
                .iter()
                .find(|e| e.path == string(&root.join("nested")))
                .unwrap()
                .logical_bytes,
            16384
        );
        drop(s);
        let root_view = snapshot_view(&run, &string(&root)).unwrap();
        assert_eq!(root_view.scanned_directories, 6);
        assert_eq!(
            root_view
                .entries
                .iter()
                .filter(|e| e.kind != "file" && e.parent_path == string(&root))
                .map(|e| e.directory_count)
                .sum::<u64>(),
            5
        );
        assert!(root_view.view_detail_complete);
        let affected = snapshot_view(&run, &string(&root.join("nested/child"))).unwrap();
        assert_eq!(affected.scanned_directories, 2);
        assert!(!affected.view_detail_complete);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn oversized_index_falls_back_to_small_prioritized_cache() {
        let root = fixture();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let key = cache_key(std::slice::from_ref(&root), true);
        let mut value = cache_value(&key, &run);
        let mut shallow = value.clone();
        shallow.index.clear();
        shallow.index_complete = false;
        shallow.file_details = FileDetails::default();
        shallow.snapshot.view_detail_complete = false;
        let shallow_bytes = bounded_cache_bytes(&shallow, MAX_CACHE_FILE_BYTES)
            .unwrap()
            .len();
        let root_path = string(&root);
        let limit = (shallow_bytes
            + cache_codec::index_row_len(
                &root_path,
                &value.index[&root_path],
                cache_codec::root_prefix(&value.snapshot.roots),
            )) as u64;
        let data = cache_bytes(&mut value, limit).unwrap();
        assert!(data.len() as u64 <= limit);
        assert!(value.index.contains_key(&string(&root)));
        assert!(!value
            .index
            .contains_key(&string(&root.join("nested/child"))));
        assert!(!value.index_complete);
        assert_eq!(value.snapshot.scanned_files, 1);
        assert_eq!(value.snapshot.logical_bytes, 16384);
        assert!(cache_bytes(&mut value, 1).is_none());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn binary_cache_reopens_without_file_details_and_preserves_exact_entry_values() {
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let mut value = cache_value(&key, &run);
        for path in [
            "/",
            "relative",
            "/some//odd/./bundle.app/",
            "/with-🗂️/name",
            "/dot/.app",
            "/dot/..app",
            "/dot/..",
            "",
        ] {
            value
                .index
                .insert(path.into(), new_entry(Path::new(path), true));
        }
        value.index.insert(
            "intentionally-distinct-key".into(),
            DiskEntry {
                path: "/row/path".into(),
                name: "a label\nwith whitespace".into(),
                parent_path: "/custom/parent\0".into(),
                kind: "non-directory-test-kind".into(),
                allocated_bytes: u64::MAX,
                logical_bytes: 1 << 63,
                file_count: 127,
                directory_count: 128,
                complete: true,
            },
        );
        value
            .file_details
            .rows
            .insert("/🧪/test".into(), (0, u64::MAX));
        let data = bounded_cache_bytes(&value, MAX_CACHE_FILE_BYTES).unwrap();
        assert_eq!(&data[..8], b"CUBC\x04\x00\x00\x00");
        let decoded = decode_cache_bytes(&data).unwrap();
        assert_eq!(decoded.version, CACHE_VERSION);
        assert_eq!(decoded.key, value.key);
        assert_eq!(decoded.index_complete, value.index_complete);
        assert_eq!(
            serde_json::to_value(&decoded.snapshot).unwrap(),
            serde_json::to_value(&value.snapshot).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&decoded.index).unwrap(),
            serde_json::to_value(&value.index).unwrap()
        );
        assert_eq!(decoded.file_details.rows, value.file_details.rows);
        let path = root.join("binary-cache.json");
        fs::write(&path, &data).unwrap();
        let reopen = read_cache_view_at(&path, &key, false, false).unwrap();
        assert!(reopen.file_details.rows.is_empty());
        let restored = run_from_cache(reopen, true);
        assert!(restored.file_details_full.load(Ordering::Relaxed));
        assert!(restored.file_details.lock().unwrap().rows.is_empty());
        assert_eq!(
            read_cache_at(&path, &key, false).unwrap().file_details.rows,
            value.file_details.rows
        );
        assert!(read_cache_at(&path, "different scope", false).is_none());
        let legacy = serde_json::to_vec(&value).unwrap();
        assert_eq!(
            decode_cache_bytes(&legacy).unwrap().version,
            LEGACY_CACHE_VERSION
        );
        fs::write(&path, legacy).unwrap();
        assert_eq!(
            read_cache_view_at(&path, &key, false, false)
                .unwrap()
                .file_details
                .rows,
            value.file_details.rows
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn binary_cache_header_and_reopen_do_not_decode_detail_payload() {
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let mut data = bounded_cache_bytes(&cache_value(&key, &run), MAX_CACHE_FILE_BYTES).unwrap();
        let header_end = 12 + u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let index_start = header_end + 4;
        let index_end = index_start
            + u32::from_le_bytes(data[header_end..index_start].try_into().unwrap()) as usize;
        let details_start = index_end + 4;
        assert!(decode_cache_bytes(&data[..data.len() - 1]).is_none());
        let mut trailing = data.clone();
        trailing.push(0);
        assert!(decode_cache_bytes(&trailing).is_none());
        let mut unrecognized_version = data.clone();
        unrecognized_version[4] = 5;
        assert!(decode_cache_bytes(&unrecognized_version).is_none());
        let mut malformed_index = data.clone();
        malformed_index[index_start..index_start + 4].fill(0xff);
        assert!(decode_cache_bytes(&malformed_index).is_none());
        data[details_start..details_start + 4].fill(0xff);
        assert!(decode_cache_bytes(&data).is_none());
        let path = root.join("binary-cache.json");
        fs::write(&path, &data).unwrap();
        let (version, header) = cache_codec::read_header::<serde_json::Value>(&path).unwrap();
        assert_eq!(version, CACHE_VERSION);
        assert_eq!(header["key"], key);
        assert!(read_cache_view_at(&path, &key, false, false).is_some());
        assert!(read_cache_at(&path, &key, false).is_none());
        fs::write(&path, &malformed_index).unwrap();
        assert!(cache_codec::read_header::<serde_json::Value>(&path).is_some());
        assert!(read_cache_view_at(&path, &key, false, false).is_none());
        fs::write(&path, &data[..data.len() - 1]).unwrap();
        assert!(cache_codec::read_header::<serde_json::Value>(&path).is_none());
        assert!(read_cache_view_at(&path, &key, false, false).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn projected_reopen_defers_directory_rows_and_adjacency_until_first_view() {
        let root = fixture();
        let third = root.join("nested/child/third");
        fs::create_dir_all(third.join("fourth")).unwrap();
        fs::write(third.join("payload"), [7u8; 8192]).unwrap();
        let key = cache_key(std::slice::from_ref(&root), true);
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let mut value = cache_value(&key, &run);
        let relative = string(&root.join("nested/child"));
        let old = run_from_cache(value.clone(), true);
        assert!(old.index.lock().unwrap().adjacency.get().is_none());

        let mut data = cache_bytes(&mut value, MAX_CACHE_FILE_BYTES).unwrap();
        let header_end = 12 + u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let index_end = header_end
            + 4
            + u32::from_le_bytes(data[header_end..header_end + 4].try_into().unwrap()) as usize;
        // Reopening or navigating reads no historical details, unlike comparison.
        data[index_end + 4..index_end + 8].fill(0xff);
        let path = root.join("test-reopen.json");
        fs::write(&path, data).unwrap();
        let reopened = read_reopened_cache_at(&path, &key, false).unwrap();
        assert!(reopened.value.index.is_empty());
        let reopened = run_from_reopened_cache(reopened, true);
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Pending);
        {
            let index = reopened.index.lock().unwrap();
            assert!(index.is_empty());
            assert!(index.adjacency.get().is_none());
        }
        {
            let source = reopened.snapshot.lock().unwrap();
            assert!(source
                .treemap_entries
                .iter()
                .any(|row| row.path == string(&third)));
            assert_eq!(
                serde_json::to_value(&source.treemap_entries).unwrap(),
                serde_json::to_value(&old.snapshot.lock().unwrap().treemap_entries).unwrap()
            );
        }
        assert!(read_cache_at(&path, &key, false).is_none());
        touch_cache(&path);
        let view = snapshot_view(&reopened, &relative).unwrap();
        let expected = snapshot_view(&old, &relative).unwrap();
        assert_eq!(view.view_detail_complete, expected.view_detail_complete);
        assert_eq!(view.allocated_bytes, expected.allocated_bytes);
        let entries_by_path = |mut entries: Vec<DiskEntry>| {
            entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
            serde_json::to_value(entries).unwrap()
        };
        assert_eq!(
            entries_by_path(view.entries),
            entries_by_path(expected.entries)
        );
        assert_eq!(
            serde_json::to_value(&view.treemap_entries).unwrap(),
            serde_json::to_value(&expected.treemap_entries).unwrap()
        );
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Loaded);
        assert!(reopened.index.lock().unwrap().adjacency.get().is_some());
        fs::remove_file(path).unwrap();
        // Once loaded, measured rows remain available independently of eviction.
        assert!(
            snapshot_view(&reopened, &relative)
                .unwrap()
                .view_detail_complete
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn projected_reopen_retries_after_transient_storage_failure() {
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let mut value = cache_value(&key, &run);
        let data = cache_bytes(&mut value, MAX_CACHE_FILE_BYTES).unwrap();
        let path = root.join("retry-reopen.json");
        fs::write(&path, data).unwrap();
        let reopened =
            run_from_reopened_cache(read_reopened_cache_at(&path, &key, false).unwrap(), true);

        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Pending);
        assert!(!ensure_resident_index_with_storage(&reopened, || {
            Err("Cache storage is busy in another process".into())
        }));
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Pending);
        assert!(reopened.index.lock().unwrap().is_empty());

        let view = snapshot_view(&reopened, &string(&root.join("nested/child"))).unwrap();
        assert!(view.view_detail_complete);
        assert_eq!(lazy_index_state(&reopened), LazyIndexState::Loaded);
        assert!(!reopened.index.lock().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn projected_reopen_fails_closed_on_eviction_mutation_or_corruption() {
        use std::io::{Seek, SeekFrom, Write};
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let mut value = cache_value(&key, &run);
        let data = cache_bytes(&mut value, MAX_CACHE_FILE_BYTES).unwrap();
        let path = root.join("test-reopen.json");
        let header_end = 12 + u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let index_end = header_end
            + 4
            + u32::from_le_bytes(data[header_end..header_end + 4].try_into().unwrap()) as usize;
        for operation in [
            "evict",
            "replace",
            "modify-in-place",
            "corrupt-index",
            "valid-index-with-wrong-seal",
        ] {
            let mut input = data.clone();
            if operation == "corrupt-index" {
                input[header_end + 4..header_end + 8].fill(0xff);
            }
            fs::write(&path, input).unwrap();
            let reopened =
                run_from_reopened_cache(read_reopened_cache_at(&path, &key, false).unwrap(), true);
            match operation {
                "evict" => fs::remove_file(&path).unwrap(),
                "replace" => {
                    let successor = path.with_extension("new");
                    fs::write(&successor, &data).unwrap();
                    fs::rename(successor, &path).unwrap();
                }
                "modify-in-place" => {
                    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
                    let original_mtime = file.metadata().unwrap().modified().unwrap();
                    file.seek(SeekFrom::End(-1)).unwrap();
                    file.write_all(&[data[data.len() - 1] ^ 1]).unwrap();
                    file.set_modified(original_mtime).unwrap();
                }
                "corrupt-index" => {}
                "valid-index-with-wrong-seal" => {
                    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
                    file.seek(SeekFrom::Start((index_end - 1) as u64)).unwrap();
                    // Flip the last row's directory count without changing
                    // the varint width or its structural validity.
                    file.write_all(&[data[index_end - 1] ^ 1]).unwrap();
                    touch_cache(&path);
                }
                _ => unreachable!(),
            }
            assert!(!ensure_resident_index(&reopened), "{operation}");
            assert_eq!(lazy_index_state(&reopened), LazyIndexState::Invalid);
            assert!(
                !snapshot_view(&reopened, &string(&root))
                    .unwrap()
                    .view_detail_complete
            );
            assert!(reopened.index.lock().unwrap().is_empty());
            fs::write(&path, &data).unwrap();
            assert!(
                !ensure_resident_index_with_storage(&reopened, || {
                    panic!("{operation} must not acquire storage again");
                }),
                "{operation} must not retry"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn desktop_seed_is_locked_read_only_and_requires_exact_completed_scope() {
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let mut cache = cache_value(&key, &run);
        let directory = root.join("disk-scans");
        fs::create_dir(&directory).unwrap();
        let path = directory.join("fixture.json");
        let bytes = bounded_cache_bytes(&cache, MAX_CACHE_FILE_BYTES).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(desktop_seed_at(&path, &key, None).is_none());
        assert!(!directory.join("storage.lock").exists());
        drop(cache_process_lock_at(&directory, false).unwrap());
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let seed = desktop_seed_at(&path, &key, None).unwrap();
        assert_eq!(seed.cache.snapshot.scan_id, cache.snapshot.scan_id);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        drop(seed);
        let other_policy = cache_key(std::slice::from_ref(&root), false);
        assert!(desktop_seed_at(&path, &other_policy, None).is_none());
        cache.snapshot.status = "cancelled".into();
        fs::write(
            &path,
            bounded_cache_bytes(&cache, MAX_CACHE_FILE_BYTES).unwrap(),
        )
        .unwrap();
        assert!(desktop_seed_at(&path, &key, None).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compact_v4_rebuilds_projection_and_rejects_valid_but_corrupt_index_rows() {
        let root = fixture();
        let third = root.join("nested/child/third");
        fs::create_dir_all(&third).unwrap();
        fs::write(third.join("payload"), [3u8; 8192]).unwrap();
        let key = cache_key(std::slice::from_ref(&root), true);
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let mut value = cache_value(&key, &run);
        let expected_projection =
            treemap_projection(&value.snapshot, &value.index, &value.snapshot.entries);
        let expected_index = serde_json::to_value(&value.index).unwrap();
        let expected_details = value.file_details.rows.clone();
        assert!(expected_projection
            .iter()
            .any(|row| row.path == string(&third)));
        let budget = bounded_cache_bytes(&value, MAX_CACHE_FILE_BYTES)
            .unwrap()
            .len();
        let data = cache_bytes(&mut value, budget as u64).unwrap();
        assert_eq!(data.len(), budget);
        let path = root.join("compact-cache.json");
        fs::write(&path, &data).unwrap();
        let (_, header) = cache_codec::read_header::<serde_json::Value>(&path).unwrap();
        assert_eq!(header["navigation_projection_omitted"], true);
        assert_eq!(header["navigation_index_seal"].as_str().unwrap().len(), 16);
        assert!(header["snapshot"].get("treemapEntries").is_none());
        let reopened = read_reopened_cache_at(&path, &key, false).unwrap();
        assert!(reopened.locator.is_none());
        let decoded = read_cache_at(&path, &key, false).unwrap();
        assert_eq!(decoded.file_details.rows, expected_details);
        assert_eq!(
            serde_json::to_value(&decoded.index).unwrap(),
            expected_index
        );
        let restored = run_from_reopened_cache(reopened, true);
        assert_eq!(
            serde_json::to_value(&restored.snapshot.lock().unwrap().treemap_entries).unwrap(),
            serde_json::to_value(expected_projection).unwrap()
        );

        let mut corrupted = data;
        let header_end = 12 + u32::from_le_bytes(corrupted[8..12].try_into().unwrap()) as usize;
        let index_end = header_end
            + 4
            + u32::from_le_bytes(corrupted[header_end..header_end + 4].try_into().unwrap())
                as usize;
        // The last counter remains a structurally valid varint. Only the
        // seal distinguishes this index from valid compact rows.
        corrupted[index_end - 1] ^= 1;
        assert!(decode_cache_bytes(&unsealed_v4_header(&corrupted)).is_some());
        assert!(decode_cache_bytes(&corrupted).is_none());
        fs::write(&path, &corrupted).unwrap();
        assert!(read_cache_at(&path, &key, false).is_none());
        assert!(read_reopened_cache_at(&path, &key, false).is_none());
        let field = b"\"navigation_index_seal\"";
        let start = corrupted[..header_end]
            .windows(field.len())
            .position(|bytes| bytes == field)
            .unwrap();
        corrupted[start + 1] = b'x';
        assert!(decode_cache_bytes(&corrupted).is_none());
        fs::write(&path, &corrupted).unwrap();
        assert!(read_reopened_cache_at(&path, &key, false).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unprojected_v4_and_v3_use_the_compatible_eager_index_path() {
        let root = fixture();
        let key = cache_key(std::slice::from_ref(&root), true);
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let mut value = cache_value(&key, &run);
        let old_v4 =
            unsealed_v4_header(&bounded_cache_bytes(&value, MAX_CACHE_FILE_BYTES).unwrap());
        let projected_empty = cache_codec::encode(&value, MAX_CACHE_FILE_BYTES, true).unwrap();
        value.version = LEGACY_CACHE_VERSION;
        let legacy = serde_json::to_vec(&value).unwrap();
        let path = root.join("test-reopen.json");
        for bytes in [old_v4, legacy] {
            fs::write(&path, bytes).unwrap();
            let reopened = read_reopened_cache_at(&path, &key, false).unwrap();
            assert!(reopened.locator.is_none());
            assert!(!reopened.value.index.is_empty());
            let reopened = run_from_reopened_cache(reopened, true);
            assert!(reopened.index.lock().unwrap().adjacency.get().is_none());
            assert!(
                snapshot_view(&reopened, &string(&root))
                    .unwrap()
                    .view_detail_complete
            );
        }
        // Older sealed headers could legitimately have an empty projection.
        // Keep that case lazy instead of conflating it with compaction.
        fs::write(&path, projected_empty).unwrap();
        let reopened = read_reopened_cache_at(&path, &key, false).unwrap();
        assert!(reopened.value.snapshot.treemap_entries.is_empty());
        assert!(reopened.locator.is_some());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn shared_cache_budget_keeps_many_small_snapshots_when_space_remains() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let directory = root.join("many-snapshots");
        let settings = root.join("settings/disk-cache-limit");
        fs::create_dir(&directory).unwrap();
        for index in 0..160 {
            fs::write(directory.join(format!("scope-{index}.json")), b"{}").unwrap();
        }
        for tier in [64, 256, 512, 1024] {
            let response = set_disk_cache_limit_at(&directory, &settings, tier).unwrap();
            assert!(response.used_bytes < tier * MIB);
            assert_eq!(cache_files(&directory, false).unwrap().len(), 160);
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn disk_cache_limit_is_persisted_and_prunes_allocated_snapshot_bytes() {
        use std::io::Write;
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let directory = root.join("snapshots");
        let settings = root.join("settings/disk-cache-limit");
        fs::create_dir(&directory).unwrap();
        assert_eq!(read_cache_limit(&settings), 1024);
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, b"128\n").unwrap();
        assert_eq!(read_cache_limit(&settings), 1024);
        assert!(!supported_cache_limit(128));
        assert!(supported_cache_limit(512));
        assert!(supported_cache_limit(1024));
        let names = ["old.json", "recent.json", "scope.partial.json"];
        let chunk = vec![0x5a; MIB as usize];
        for name in names {
            let mut file = fs::File::create(directory.join(name)).unwrap();
            for _ in 0..24 {
                file.write_all(&chunk).unwrap();
            }
            file.sync_all().unwrap();
        }
        let before: u64 = cache_files(&directory, false)
            .unwrap()
            .iter()
            .map(|file| file.bytes)
            .sum();
        assert!(before > 64 * MIB);
        assert!(before <= 128 * MIB);
        let response = set_disk_cache_limit_at(&directory, &settings, 64).unwrap();
        assert!(!directory.join("scope.partial.json").exists());
        assert!(directory.join("old.json").exists());
        assert!(directory.join("recent.json").exists());
        let measured: u64 = ["old.json", "recent.json"]
            .iter()
            .map(|name| allocated(&fs::metadata(directory.join(name)).unwrap()))
            .sum();
        assert_eq!(response.used_bytes, measured);
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            serde_json::json!({"limitMiB": 64, "usedBytes": measured})
        );
        assert_eq!(read_cache_limit(&settings), 64);
        let raised = set_disk_cache_limit_at(&directory, &settings, 1024).unwrap();
        assert_eq!(raised.limit_mib, 1024);
        assert_eq!(raised.used_bytes, measured);
        assert_eq!(read_cache_limit(&settings), 1024);
        let err = set_disk_cache_limit(96).unwrap_err();
        assert!(err.contains("1024"), "unexpected error: {err}");
        fs::remove_dir_all(&directory).unwrap();
        assert_eq!(read_cache_limit(&settings), 1024);
        assert!(cache_files(&directory, false).unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn default_1024_mib_cache_budget_admits_above_512_mib_envelopes() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        struct Restore(Option<(PathBuf, Option<Vec<u8>>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                if let Some((path, previous)) = self.0.take() {
                    if let Some(bytes) = previous {
                        let _ = fs::write(&path, bytes);
                    } else {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
        let _restore = Restore(cache_limit_path().map(|p| {
            let prev = fs::read(&p).ok();
            (p, prev)
        }));
        let root = fixture();
        let directory = root.join("cache-1024");
        let settings = root.join("settings/disk-cache-limit");
        fs::create_dir(&directory).unwrap();
        assert_eq!(read_cache_limit(&settings), DEFAULT_CACHE_LIMIT_MIB);
        assert_eq!(DEFAULT_CACHE_LIMIT_MIB, 1024);
        assert_eq!(set_disk_cache_limit(512).unwrap().limit_mib, 512);
        let db = directory.join("scope.index.sqlite");
        {
            let _storage = cache_storage_lock().lock().unwrap();
            assert!(reserve_incremental_bytes(&db, 600 * MIB).is_err());
        }
        assert_eq!(set_disk_cache_limit(1024).unwrap().limit_mib, 1024);
        {
            let _storage = cache_storage_lock().lock().unwrap();
            assert!(reserve_incremental_bytes(&db, 600 * MIB).is_ok());
            assert!(reserve_incremental_bytes(&db, 1024 * MIB).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn disk_cache_budget_counts_checkpoints_and_evicts_old_entries() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let directory = root.join("cache-budget");
        fs::create_dir(&directory).unwrap();
        let old = directory.join("old.json");
        let partial = directory.join("scope.partial.json");
        let keep = directory.join("recent.json");
        fs::write(&old, [0u8; 32]).unwrap();
        fs::write(&partial, [0u8; 32]).unwrap();
        fs::write(&keep, [0u8; 32]).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let block_bytes = allocated(&fs::metadata(&keep).unwrap());
        trim_cache_directory(&directory, Some(&keep), block_bytes * 2, 2).unwrap();
        assert!(!partial.exists());
        assert!(old.exists());
        assert!(keep.exists());
        trim_cache_directory(&directory, Some(&keep), block_bytes, 1).unwrap();
        assert!(!old.exists());
        assert!(keep.exists());
        assert_eq!(
            fs::read_dir(&directory)
                .unwrap()
                .flatten()
                .map(|e| e.metadata().unwrap().len())
                .sum::<u64>(),
            32
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cancellation_synchronously_saves_progress_and_finished_runs_keep_last_good() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let run = fixture_run(&root);
        let id = unique_id(&run, "cancel-api");
        scan_roots(run.clone(), vec![root.clone()]);
        let key = cache_key(std::slice::from_ref(&root), true);
        let previous_active = {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert(id.clone(), run.clone());
            reg.active.replace(id.clone())
        };
        write_cache(&key, &run, false);
        let good_bytes = fs::read(cache_file(&key).unwrap()).unwrap();
        // Cancelling a finished source publishes it without changing its status.
        let finished = cancel_disk_scan(id.clone()).unwrap();
        assert_eq!(finished.status, "complete");
        assert!(!run.cancelled.load(Ordering::Relaxed));
        assert!(!checkpoint_file(&key).unwrap().exists());
        run.snapshot.lock().unwrap().status = "running".into();
        run.finalized.store(false, Ordering::Relaxed);
        registry().lock().unwrap().active = Some(id.clone());
        cancel_disk_scan(id.clone()).unwrap();
        assert!(run.cancelled.load(Ordering::Relaxed));
        let partial = read_cache_at(&checkpoint_file(&key).unwrap(), &key, true).unwrap();
        assert_eq!(partial.snapshot.scanned_files, 1);
        assert_eq!(partial.snapshot.status, "cancelled");
        assert_eq!(fs::read(cache_file(&key).unwrap()).unwrap(), good_bytes);
        for status in ["cancelled", "failed"] {
            run.finalized.store(false, Ordering::Relaxed);
            registry().lock().unwrap().active = Some(id.clone());
            run.snapshot.lock().unwrap().status = status.into();
            finish_run(&key, &run);
            assert!(registry().lock().unwrap().active.is_none());
            assert_eq!(fs::read(cache_file(&key).unwrap()).unwrap(), good_bytes);
        }
        {
            let mut reg = registry().lock().unwrap();
            reg.runs.remove(&id);
            reg.cached.remove(&key);
            reg.active = previous_active;
        }
        let _ = fs::remove_file(cache_file(&key).unwrap());
        let _ = fs::remove_file(checkpoint_file(&key).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn basic_snapshot_policy_rejects_protected_path_without_reading_it() {
        let root = home().unwrap();
        let mut run = fixture_run(&root);
        Arc::get_mut(&mut run).unwrap().allow_protected = false;
        assert!(
            snapshot_view(&run, &string(&root.join("Documents/nonexistent-fixture")))
                .unwrap_err()
                .starts_with("permission-required:")
        );
        assert!(
            snapshot_view(&run, &string(&root.join("projects/archive.photoslibrary")))
                .unwrap_err()
                .starts_with("permission-required:")
        );
    }
    #[test]
    #[ignore = "focused cache size benchmark; synthetic directory summaries only"]
    fn benchmark_compact_directory_cache_size() {
        let root = fixture();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let key = cache_key(std::slice::from_ref(&root), true);
        let mut value = cache_value(&key, &run);
        for n in 0..MAX_INDEX_DIRECTORIES.saturating_sub(value.index.len()) {
            let path = root.join(format!(
                "project-{}/target/debug/deps/directory-{n}",
                n / 100
            ));
            let mut row = new_entry(&path, true);
            row.allocated_bytes = 4096;
            row.file_count = 3;
            row.directory_count = 1;
            row.complete = true;
            value.index.insert(string(&path), row);
        }
        let uncompressed_entry_json_bytes = serde_json::to_vec(&value.index).unwrap().len();
        let started = Instant::now();
        let data = cache_bytes(&mut value, MAX_CACHE_FILE_BYTES).unwrap();
        let serialize_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        let decoded = decode_cache_bytes(&data).unwrap();
        let deserialize_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(decoded.index.len(), MAX_INDEX_DIRECTORIES);
        println!(
            "{}",
            serde_json::json!({"directories": decoded.index.len(), "compactCacheBytes": data.len(),
            "fullEntryIndexJsonBytes": uncompressed_entry_json_bytes, "serializeMs": serialize_ms, "deserializeMs": deserialize_ms,
            "singleFileLimitBytes": MAX_CACHE_FILE_BYTES, "allCacheLimitBytes": DEFAULT_CACHE_LIMIT_MIB * MIB})
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn running_root_view_uses_current_shallow_progress_and_inflight_children() {
        let root = fixture();
        let run = fixture_run(&root);
        let mut stale_root = new_entry(&root, true);
        stale_root.allocated_bytes = 4096;
        run.index
            .lock()
            .unwrap()
            .insert(string(&root), stale_root.clone());
        stale_root.allocated_bytes = 32768;
        stale_root.logical_bytes = 16384;
        stale_root.file_count = 1;
        let mut inflight = new_entry(&root.join("nested"), true);
        inflight.allocated_bytes = 28672;
        run.snapshot.lock().unwrap().entries = vec![stale_root, inflight];
        let view = snapshot_view(&run, &string(&root)).unwrap();
        assert_eq!(view.allocated_bytes, 32768);
        assert_eq!(view.logical_bytes, 16384);
        assert_eq!(view.scanned_files, 1);
        assert!(view
            .entries
            .iter()
            .any(|e| e.path == string(&root.join("nested"))));
        assert!(!view.view_detail_complete);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn inflight_run_survives_its_own_checkpoint_restore_and_remains_cancellable() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home().unwrap().join(format!(
            ".macdisk-inflight-fixture-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let run = fixture_run(&root);
        let id = unique_id(&run, "inflight");
        let key = cache_key(std::slice::from_ref(&root), true);
        let previous_active = {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert(id.clone(), run.clone());
            reg.active.replace(id.clone())
        };
        write_cache(&key, &run, true);
        let response = start_disk_scan_with_options(Some(string(&root)), false, true).unwrap();
        assert_eq!(response.status, "running");
        assert!(!response.cache_hit);
        assert!(Arc::ptr_eq(
            registry().lock().unwrap().runs.get(&id).unwrap(),
            &run
        ));
        cancel_disk_scan(id.clone()).unwrap();
        assert!(run.cancelled.load(Ordering::Relaxed));
        // A checkpoint read after cancellation must still not replace the source Run.
        let _ = start_disk_scan_with_options(Some(string(&root)), false, true).unwrap();
        assert!(Arc::ptr_eq(
            registry().lock().unwrap().runs.get(&id).unwrap(),
            &run
        ));
        assert!(
            start_disk_scan_with_options(Some(string(&root.join("other"))), false, true)
                .unwrap_err()
                .contains("already running")
        );
        {
            let mut reg = registry().lock().unwrap();
            reg.runs.remove(&id);
            reg.cached.remove(&key);
            reg.active = previous_active;
        }
        let _ = fs::remove_file(checkpoint_file(&key).unwrap());
    }
    #[test]
    fn coverage_gap_does_not_hide_complete_current_layer_detail() {
        let root = fixture();
        let run = fixture_run(&root);
        scan_roots(run.clone(), vec![root.clone()]);
        let path = string(&root.join("nested"));
        run.index.lock().unwrap().get_mut(&path).unwrap().complete = false;
        run.snapshot
            .lock()
            .unwrap()
            .entries
            .iter_mut()
            .find(|e| e.path == path)
            .unwrap()
            .complete = false;
        let view = snapshot_view(&run, &path).unwrap();
        assert!(view.view_detail_complete);
        assert!(!view.coverage_complete);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn shallow_progress_and_checkpoint_stay_small_with_many_long_directory_names() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let run = fixture_run(&root);
        let id = unique_id(&run, "shallow-budget");
        let key = cache_key(std::slice::from_ref(&root), true);
        {
            let mut s = run.snapshot.lock().unwrap();
            let mut summary = new_entry(&root, true);
            summary.allocated_bytes = 4096;
            summary.directory_count = 1;
            s.entries.push(summary);
            s.allocated_bytes = 4096;
            s.scanned_directories = 1;
        }
        let mut p = Progress {
            root: root.clone(),
            ..Progress::default()
        };
        for n in 0..50_001 {
            let path = root.join(format!("{n:06}-{}", "x".repeat(220)));
            emit_directory(
                ClosedDirectory {
                    path,
                    totals: Totals {
                        allocated: 4096,
                        directories: 1,
                        ..Totals::default()
                    },
                    retained: false,
                },
                &mut p,
            );
        }
        assert!(p.rows.len() <= MAX_SHALLOW_DIRECTORY_ROWS);
        assert!(p.row_bytes <= MAX_SHALLOW_BYTES);
        p.dirs = 50_001;
        p.bytes = 50_001 * 4096;
        flush(&run, &mut p);
        let snapshot = run.snapshot.lock().unwrap().clone();
        assert!(snapshot.entries.len() <= MAX_SHALLOW_DIRECTORY_ROWS);
        assert_eq!(snapshot.scanned_directories, 50_002);
        assert_eq!(snapshot.allocated_bytes, 50_002 * 4096);
        assert!(snapshot.issues.iter().any(|i| i.kind == "summary-limit"));
        assert!(!coverage_issues(&run, &snapshot));
        assert!(serde_json::to_vec(&snapshot).unwrap().len() < 2 * MAX_SHALLOW_BYTES);
        let previous_active = registry().lock().unwrap().active.replace(id);
        write_cache(&key, &run, true);
        let checkpoint = read_cache(&key).unwrap();
        assert_eq!(checkpoint.snapshot.scanned_directories, 50_002);
        assert_eq!(checkpoint.snapshot.allocated_bytes, 50_002 * 4096);
        registry().lock().unwrap().active = previous_active;
        let _ = fs::remove_file(checkpoint_file(&key).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn refresh_publishes_terminal_generation_before_attempting_new_scan() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home().unwrap().join(format!(
            ".macdisk-finalization-fixture-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let run = fixture_run(&root);
        let id = unique_id(&run, "finalization");
        {
            let mut s = run.snapshot.lock().unwrap();
            s.status = "complete".into();
            s.freshness = "verified".into();
            s.scanned_files = 17;
            s.logical_bytes = 1234;
        }
        let key = cache_key(std::slice::from_ref(&root), true);
        let previous_active = {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert(id.clone(), run.clone());
            reg.active.replace(id.clone())
        };
        // The fresh scan's nonexistent selected path fails validation. The completed
        // generation must already be durable when that new attempt is made.
        assert!(start_disk_scan_with_options(Some(string(&root)), true, true).is_err());
        assert!(run.finalized.load(Ordering::Relaxed));
        assert!(registry().lock().unwrap().active.is_none());
        let good = read_cache(&key).unwrap();
        assert_eq!(good.snapshot.scan_id, id);
        assert_eq!(good.snapshot.scanned_files, 17);
        assert_eq!(good.snapshot.logical_bytes, 1234);
        let bytes = fs::read(cache_file(&key).unwrap()).unwrap();
        finish_run(&key, &run);
        assert_eq!(fs::read(cache_file(&key).unwrap()).unwrap(), bytes);
        {
            let mut reg = registry().lock().unwrap();
            reg.runs.remove(&id);
            reg.cached.remove(&key);
            reg.active = previous_active;
        }
        let _ = fs::remove_file(cache_file(&key).unwrap());
    }
    #[test]
    #[cfg(unix)]
    fn cache_reads_and_recency_updates_reject_symlinks_and_oversized_files() {
        use std::os::unix::fs::symlink;
        let root = fixture();
        let target = root.join("target.json");
        fs::write(&target, b"{}").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let link = root.join("link.json");
        symlink(&target, &link).unwrap();
        assert!(read_cache_bytes(&link).is_none());
        touch_cache(&link);
        assert_eq!(
            fs::metadata(&target).unwrap().modified().unwrap(),
            UNIX_EPOCH
        );
        let oversized = root.join("oversized.json");
        fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_CACHE_FILE_BYTES + 1)
            .unwrap();
        assert!(read_cache_bytes(&oversized).is_none());
        assert!(read_cache_bytes(&root).is_none());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn primary_application_lists_filter_helpers_before_applying_the_limit() {
        let root = fixture();
        let run = fixture_run(&root);
        {
            let mut snapshot = run.snapshot.lock().unwrap();
            // Put helpers first to prove they cannot exhaust the application budget.
            for n in 0..600 {
                snapshot.entries.push(new_entry(
                    &root.join(format!("Host.app/Contents/Helpers/Worker-{n}.app")),
                    true,
                ));
            }
            for n in 0..200 {
                snapshot
                    .entries
                    .push(new_entry(&root.join(format!("Installed-{n}.app")), true));
            }
        }
        let applications = application_attribution(&run);
        assert_eq!(applications.len(), 200);
        assert!(applications
            .iter()
            .all(|app| primary_application(Path::new(&app.path))));
        assert!(!shallow_directory(
            &root.join("Host.app/Contents/Helpers/Worker.app"),
            &root,
            false
        ));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn application_attribution_excludes_cache_usage_in_fresh_and_saved_scans() {
        let root = fixture();
        let run = fixture_run(&root);
        let library = home().unwrap().join("Library");
        let support = library.join("Application Support/Fixture");
        let cache = library.join("Caches/Fixture");
        let container = library.join("Containers/Fixture");
        {
            let mut snapshot = run.snapshot.lock().unwrap();
            snapshot.status = "complete".into();
            snapshot.freshness = "verified".into();
            snapshot
                .entries
                .push(new_entry(&root.join("Fixture.app"), true));
            for (path, bytes) in [(&support, 20), (&cache, 80), (&container, 10)] {
                let mut row = new_entry(path, true);
                row.allocated_bytes = bytes;
                snapshot.entries.push(row);
            }
        }
        let applications = application_attribution(&run);
        assert_eq!(applications.len(), 1);
        let related = vec![string(&support), string(&container)];
        assert_eq!(applications[0].support_bytes, 30);
        assert_eq!(applications[0].associated_paths, related);
        run.snapshot.lock().unwrap().applications = applications;

        let key = cache_key(std::slice::from_ref(&root), true);
        let mut old = serde_json::to_value(cache_value(&key, &run)).unwrap();
        let old_app = &mut old["snapshot"]["applications"][0];
        old_app["cacheBytes"] = serde_json::json!(80);
        old_app["associatedPaths"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(string(&cache)));
        let file = root.join("saved-scan.json");
        fs::write(&file, serde_json::to_vec(&old).unwrap()).unwrap();
        let restored = read_cache_at(&file, &key, false).unwrap();
        let restored_app = &restored.snapshot.applications[0];
        assert_eq!(restored_app.support_bytes, 30);
        assert_eq!(restored_app.associated_paths, related);
        assert!(serde_json::to_value(restored_app)
            .unwrap()
            .get("cacheBytes")
            .is_none());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn application_progress_excludes_nested_helper_bundles() {
        let root = fixture();
        let app = root.join("Applications/Host.app");
        fs::create_dir_all(app.join("Contents/Helpers/Worker.app")).unwrap();
        fs::write(app.join("Contents/Helpers/Worker.app/helper"), [1u8; 4096]).unwrap();
        let run = fixture_run(&root);
        scan_job(&run, &app, &root, &Mutex::new(HardlinkOwners::new()), true);
        let snapshot = run.snapshot.lock().unwrap();
        assert_eq!(snapshot.applications.len(), 1);
        assert_eq!(snapshot.applications[0].path, string(&app));
        drop(snapshot);
        let applications = application_attribution(&run);
        assert_eq!(applications.len(), 1);
        assert_eq!(applications[0].path, string(&app));
        assert!(run
            .index
            .lock()
            .unwrap()
            .contains_key(&string(&app.join("Contents/Helpers/Worker.app"))));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn app_progress_reserves_install_slots_while_reporting_other_copies() {
        let root = fixture();
        let run = fixture_run(&root);
        let user_applications = root.join("Applications");
        let mut p = Progress {
            user_applications: Some(user_applications.clone()),
            ..Progress::default()
        };
        for n in 0..=MAX_APPLICATIONS {
            let path = root.join(format!("Build-{n}.app"));
            p.app_candidates
                .push(DiskApplication::from(&new_entry(&path, true)));
        }
        let app = user_applications.join("Installed.app");
        p.app_candidates
            .push(DiskApplication::from(&new_entry(&app, true)));
        flush(&run, &mut p);
        let snapshot = run.snapshot.lock().unwrap();
        assert_eq!(snapshot.applications.len(), MAX_APPLICATIONS + 1);
        assert!(snapshot.application_copies_truncated);
        assert_eq!(snapshot.applications.last().unwrap().path, string(&app));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn old_app_cache_recovers_installs_from_the_directory_index() {
        let root = fixture();
        let run = fixture_run(&root);
        let mut snapshot = run.snapshot.lock().unwrap().clone();
        let app = new_entry(Path::new("/Applications/Fixture.app"), true);
        let copy = new_entry(&root.join("Fixture.app"), true);
        snapshot.applications = vec![DiskApplication::from(&copy); MAX_APPLICATIONS];
        let index = HashMap::from([(app.path.clone(), app.clone())]);
        restore_cached_applications(&mut snapshot, &index);
        restore_cached_applications(&mut snapshot, &index);
        assert_eq!(snapshot.applications.len(), MAX_APPLICATIONS + 1);
        assert_eq!(snapshot.applications.last().unwrap().path, app.path);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn nonrefresh_cache_read_publishes_new_terminal_instead_of_returning_old_last_good() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = home().unwrap().join(format!(
            ".macdisk-exact-terminal-fixture-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let baseline = fixture_run(&root);
        let old_id = unique_id(&baseline, "old-good");
        baseline.snapshot.lock().unwrap().status = "complete".into();
        baseline.snapshot.lock().unwrap().freshness = "verified".into();
        let key = cache_key(std::slice::from_ref(&root), true);
        let previous_active = registry().lock().unwrap().active.replace(old_id.clone());
        write_cache(&key, &baseline, false);
        let new_run = fixture_run(&root);
        let new_id = unique_id(&new_run, "new-terminal");
        {
            let mut s = new_run.snapshot.lock().unwrap();
            s.status = "complete".into();
            s.freshness = "verified".into();
            s.scanned_files = 234;
            s.logical_bytes = 3456;
        }
        {
            let mut reg = registry().lock().unwrap();
            reg.active = Some(new_id.clone());
            reg.runs.insert(new_id.clone(), new_run.clone());
        }
        let exact = start_disk_scan_with_options(Some(string(&root)), false, true).unwrap();
        assert_eq!(exact.scan_id, new_id);
        assert_eq!(exact.scanned_files, 234);
        assert!(new_run.finalized.load(Ordering::Relaxed));
        assert!(registry().lock().unwrap().active.is_none());
        // Disk-only lookup simulates a fresh core process without in-memory cache state.
        registry().lock().unwrap().cached.remove(&key);
        let disk_only = read_cache(&key).unwrap();
        assert_eq!(disk_only.snapshot.scan_id, new_id);
        assert_eq!(disk_only.snapshot.logical_bytes, 3456);
        {
            let mut reg = registry().lock().unwrap();
            reg.runs.remove(&new_id);
            reg.active = previous_active;
        }
        let _ = fs::remove_file(cache_file(&key).unwrap());
    }
    #[test]
    fn terminal_poll_and_cancel_join_cache_publication_before_returning() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let root = fixture();
        let previous_active = registry().lock().unwrap().active.clone();
        let key = cache_key(std::slice::from_ref(&root), true);
        for cancel in [false, true] {
            let run = fixture_run(&root);
            let id = unique_id(
                &run,
                if cancel {
                    "terminal-cancel"
                } else {
                    "terminal-poll"
                },
            );
            scan_roots(run.clone(), vec![root.clone()]);
            {
                let mut reg = registry().lock().unwrap();
                reg.active = Some(id.clone());
                reg.runs.insert(id.clone(), run.clone());
            }
            let terminal = if cancel {
                cancel_disk_scan(id.clone()).unwrap()
            } else {
                get_disk_scan(id.clone()).unwrap()
            };
            assert_eq!(terminal.status, "complete");
            assert!(run.finalized.load(Ordering::Relaxed));
            let persisted = read_cache_at(&cache_file(&key).unwrap(), &key, false).unwrap();
            assert_eq!(persisted.snapshot.scan_id, id);
            assert!(!persisted.index.is_empty());
            assert!(!run.cancelled.load(Ordering::Relaxed));
            let mut reg = registry().lock().unwrap();
            assert!(reg.active.is_none());
            reg.runs.remove(&id);
            reg.cached.remove(&key);
        }
        registry().lock().unwrap().active = previous_active;
        let _ = fs::remove_file(cache_file(&key).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}
