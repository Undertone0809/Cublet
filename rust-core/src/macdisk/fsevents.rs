use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Delta {
    pub dirty_dirs: BTreeSet<PathBuf>,
    pub dirty_files: BTreeMap<PathBuf, BTreeSet<OsString>>,
    pub dirty_subtrees: BTreeSet<PathBuf>,
    pub latest_event_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CatchUpResult {
    Delta(Delta),
    LiveStreamDropped,
    FallbackFull { reason: String },
}

/// A live user-space drop can be recovered from the committed cursor.
/// The old callback queue remains authoritative for terminal errors until
/// replay returns, even when the historical stream reported a valid delta.
pub(super) fn reconcile(
    live: Option<CatchUpResult>,
    replay: impl FnOnce() -> CatchUpResult,
    live_needs_full: impl FnOnce() -> bool,
) -> (CatchUpResult, bool) {
    match live {
        None => (replay(), false),
        Some(CatchUpResult::LiveStreamDropped) => {
            let result = replay();
            if matches!(result, CatchUpResult::Delta(_)) && live_needs_full() {
                return (
                    CatchUpResult::FallbackFull {
                        reason: "FSEvents live stream invalidated during historical replay".into(),
                    },
                    false,
                );
            }
            (result, false)
        }
        Some(result) => (result, true),
    }
}

pub(super) fn current_event_id() -> u64 {
    platform::current_event_id()
}

pub(super) fn volume_uuid_for_dev(dev: u64) -> Option<String> {
    platform::volume_uuid_for_dev(dev)
}

pub(super) fn catch_up_since(
    roots: &[PathBuf],
    since_event_id: u64,
    barrier_dir: Option<&Path>,
    timeout: Duration,
) -> CatchUpResult {
    platform::catch_up_since(roots, since_event_id, barrier_dir, timeout)
}

pub(super) struct LiveWatcher {
    inner: platform::LiveWatcher,
}

#[derive(Default)]
pub(super) struct WatchStatus {
    pub dirty_count: usize,
    pub first_event_at_ms: u64,
    pub last_event_at_ms: u64,
    pub needs_full: bool,
}

impl LiveWatcher {
    pub(super) fn start(
        roots: &[PathBuf],
        since_event_id: u64,
        barrier_dir: Option<&Path>,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        platform::LiveWatcher::start(roots, since_event_id, barrier_dir, notify)
            .map(|inner| Self { inner })
    }

    pub(super) fn drain_with_barrier(&self, timeout: Duration) -> CatchUpResult {
        self.inner.drain_with_barrier(timeout)
    }

    pub(super) fn status(&self) -> WatchStatus {
        self.inner.status()
    }

    pub(super) fn fail_full(&self, reason: String) {
        self.inner.fail_full(reason)
    }

    /// Discard pending changes through the supplied checkpoint. Call only after
    /// the inventory patch that covered this event ID has committed.
    pub(super) fn acknowledge_through(&self, event_id: u64) {
        self.inner.acknowledge_through(event_id)
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    pub(super) fn current_event_id() -> u64 {
        0
    }

    pub(super) fn volume_uuid_for_dev(_dev: u64) -> Option<String> {
        None
    }

    pub(super) fn catch_up_since(
        _roots: &[PathBuf],
        _since_event_id: u64,
        _barrier_dir: Option<&Path>,
        _timeout: Duration,
    ) -> CatchUpResult {
        CatchUpResult::FallbackFull {
            reason: "FSEvents is available only on macOS".into(),
        }
    }

    pub(super) struct LiveWatcher;

    impl LiveWatcher {
        pub(super) fn start(
            _roots: &[PathBuf],
            _since_event_id: u64,
            _barrier_dir: Option<&Path>,
            _notify: Arc<dyn Fn() + Send + Sync>,
        ) -> Result<Self, String> {
            Err("FSEvents is available only on macOS".into())
        }

        pub(super) fn drain_with_barrier(&self, _timeout: Duration) -> CatchUpResult {
            CatchUpResult::FallbackFull {
                reason: "FSEvents is available only on macOS".into(),
            }
        }

        pub(super) fn status(&self) -> WatchStatus {
            WatchStatus {
                needs_full: true,
                ..Default::default()
            }
        }

        pub(super) fn fail_full(&self, _reason: String) {}

        pub(super) fn acknowledge_through(&self, _event_id: u64) {}
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::fs::{self, OpenOptions};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::MetadataExt;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Condvar, Mutex, MutexGuard};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    const FLAG_MUST_SCAN_SUBDIRS: u32 = 0x0000_0001;
    const FLAG_USER_DROPPED: u32 = 0x0000_0002;
    const FLAG_KERNEL_DROPPED: u32 = 0x0000_0004;
    const FLAG_EVENT_IDS_WRAPPED: u32 = 0x0000_0008;
    const FLAG_HISTORY_DONE: u32 = 0x0000_0010;
    const FLAG_ROOT_CHANGED: u32 = 0x0000_0020;
    const FLAG_MOUNT: u32 = 0x0000_0040;
    const FLAG_UNMOUNT: u32 = 0x0000_0080;
    const FLAG_ITEM_IS_FILE: u32 = 0x0001_0000;
    const FLAG_ITEM_IS_DIR: u32 = 0x0002_0000;
    const FLAG_ITEM_IS_SYMLINK: u32 = 0x0004_0000;
    const FLAG_ITEM_IS_HARDLINK: u32 = 0x0010_0000;
    const FLAG_ITEM_IS_LAST_HARDLINK: u32 = 0x0020_0000;
    const MAX_FILES_PER_DIR: usize = 512;
    const MAX_DIRTY_FILES: usize = 32_768;
    const MAX_PENDING_PATHS: usize = 100_000;
    // Background auto-sync already debounces for several seconds in watch.rs;
    // keeping FSEvents coalescing short lets interactive refresh barriers flush
    // immediately without paying a 1.5s latency stall on back-to-back refreshes.
    const LIVE_LATENCY_SECONDS: f64 = 0.05;
    const ONE_SHOT_LATENCY_SECONDS: f64 = 0.0;

    static BARRIER_SEQUENCE: AtomicU64 = AtomicU64::new(1);

    unsafe extern "C" {
        fn cublet_fsevents_current_event_id() -> u64;
        fn cublet_fsevents_volume_uuid_for_dev(dev: u64) -> *mut c_char;
        fn cublet_fsevents_free_string(value: *mut c_char);
        fn cublet_fsevents_stream_create(
            paths: *const *const c_char,
            path_count: usize,
            since_event_id: u64,
            latency: f64,
            context: *mut c_void,
            callback: unsafe extern "C" fn(*mut c_void, *const c_char, u64, u32),
        ) -> *mut c_void;
        fn cublet_fsevents_stream_flush_sync(handle: *mut c_void);
        fn cublet_fsevents_stream_destroy(handle: *mut c_void);
    }

    pub(super) fn current_event_id() -> u64 {
        // SAFETY: This wrapper has no pointer arguments or retained state.
        unsafe { cublet_fsevents_current_event_id() }
    }

    pub(super) fn volume_uuid_for_dev(dev: u64) -> Option<String> {
        // SAFETY: The C helper returns either NULL or a uniquely-owned CString.
        let raw = unsafe { cublet_fsevents_volume_uuid_for_dev(dev) };
        let raw = NonNull::new(raw)?;
        // SAFETY: `raw` is valid through the matching free call below.
        let value = unsafe { CStr::from_ptr(raw.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: C allocated the string with strdup and requires this free.
        unsafe { cublet_fsevents_free_string(raw.as_ptr()) };
        Some(value)
    }

    #[derive(Clone, Debug)]
    struct RootIdentity {
        path: PathBuf,
        dev: u64,
        ino: u64,
        volume_uuid: String,
    }

    #[derive(Clone, Debug)]
    struct GuardedRoots {
        roots: Vec<PathBuf>,
        identities: Vec<RootIdentity>,
        barrier_dir: Option<PathBuf>,
        stream_paths: Vec<PathBuf>,
    }

    fn capture_roots(
        roots: &[PathBuf],
        barrier_dir: Option<&Path>,
    ) -> Result<GuardedRoots, String> {
        if roots.is_empty() {
            return Err("No FSEvents roots were supplied".into());
        }

        let mut identities = Vec::new();
        let mut stream_paths = Vec::new();
        let mut known_paths = BTreeSet::new();
        let mut device_uuids = BTreeMap::<u64, String>::new();

        for root in roots {
            validate_watch_path(root, "root")?;
            if super::super::internal_cache_path(root) {
                return Err("A scan root points into Cublet's internal cache".into());
            }
            let metadata = fs::metadata(root).map_err(|error| {
                format!("Cannot stat FSEvents root {}: {error}", root.display())
            })?;
            if !metadata.is_dir() {
                return Err(format!(
                    "FSEvents root is not a directory: {}",
                    root.display()
                ));
            }
            let dev = metadata.dev();
            let uuid = volume_uuid_for_dev(dev).ok_or_else(|| {
                format!("FSEvents volume UUID is unavailable for {}", root.display())
            })?;
            if device_uuids
                .insert(dev, uuid.clone())
                .is_some_and(|previous| previous != uuid)
            {
                return Err("FSEvents volume UUID changed while opening roots".into());
            }
            identities.push(RootIdentity {
                path: root.clone(),
                dev,
                ino: metadata.ino(),
                volume_uuid: uuid,
            });
            if known_paths.insert(root.clone()) {
                stream_paths.push(root.clone());
            }
        }

        let requested_barrier = barrier_dir;
        let mut barrier_dir = None;
        if let Some(barrier) = requested_barrier {
            validate_watch_path(barrier, "barrier directory")?;
            let barrier = fs::canonicalize(barrier).map_err(|error| {
                format!(
                    "Cannot canonicalize FSEvents barrier directory {}: {error}",
                    barrier.display()
                )
            })?;
            let metadata = fs::metadata(&barrier).map_err(|error| {
                format!(
                    "Cannot stat FSEvents barrier directory {}: {error}",
                    barrier.display()
                )
            })?;
            if !metadata.is_dir() {
                return Err(format!(
                    "FSEvents barrier is not a directory: {}",
                    barrier.display()
                ));
            }
            let dev = metadata.dev();
            // A barrier on another device cannot prove ordering for these roots.
            // Fall back to HistoryDone plus FlushSync for that case.
            if let Some(uuid) = device_uuids.get(&dev) {
                identities.push(RootIdentity {
                    path: barrier.clone(),
                    dev,
                    ino: metadata.ino(),
                    volume_uuid: uuid.clone(),
                });
                if known_paths.insert(barrier.clone()) {
                    stream_paths.push(barrier.clone());
                }
                barrier_dir = Some(barrier);
            }
        }

        Ok(GuardedRoots {
            roots: roots.to_vec(),
            identities,
            barrier_dir,
            stream_paths,
        })
    }

    fn validate_watch_path(path: &Path, description: &str) -> Result<(), String> {
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(format!(
                "FSEvents {description} must be a normalized absolute path"
            ));
        }
        if path.as_os_str().as_bytes().contains(&0) {
            return Err(format!("FSEvents {description} contains a NUL byte"));
        }
        Ok(())
    }

    impl GuardedRoots {
        fn validate_unchanged(&self) -> Result<(), String> {
            for identity in &self.identities {
                let metadata = fs::metadata(&identity.path).map_err(|error| {
                    format!(
                        "FSEvents watched path changed {}: {error}",
                        identity.path.display()
                    )
                })?;
                if !metadata.is_dir()
                    || metadata.dev() != identity.dev
                    || metadata.ino() != identity.ino
                {
                    return Err(format!(
                        "FSEvents watched path changed: {}",
                        identity.path.display()
                    ));
                }
                if volume_uuid_for_dev(identity.dev).as_deref()
                    != Some(identity.volume_uuid.as_str())
                {
                    return Err(format!(
                        "FSEvents volume UUID changed for {}",
                        identity.path.display()
                    ));
                }
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct BarrierProgress {
        file_path: PathBuf,
        dir_path: PathBuf,
        after_event_id: u64,
        seen: bool,
    }

    #[derive(Default)]
    struct WatchState {
        history_done: bool,
        dirty_dirs: BTreeMap<PathBuf, u64>,
        dirty_files: BTreeMap<PathBuf, BTreeMap<OsString, u64>>,
        dirty_file_total: usize,
        dirty_subtrees: BTreeMap<PathBuf, u64>,
        latest_event_id: u64,
        first_event_at_ms: u64,
        last_event_at_ms: u64,
        needs_full: Option<(String, u64)>,
        live_stream_dropped: bool,
        pending_barrier: Option<BarrierProgress>,
    }

    impl WatchState {
        fn status(&self) -> WatchStatus {
            // Scheduling only needs the queue size. Materializing and
            // deduplicating every path on each wake is quadratic in a burst.
            WatchStatus {
                dirty_count: self.pending_count() + usize::from(self.live_stream_dropped),
                first_event_at_ms: self.first_event_at_ms,
                last_event_at_ms: self.last_event_at_ms,
                needs_full: self.needs_full.is_some(),
            }
        }

        fn interruption(&self) -> Option<CatchUpResult> {
            if let Some((reason, _)) = &self.needs_full {
                return Some(fallback(reason.clone()));
            }
            self.live_stream_dropped
                .then_some(CatchUpResult::LiveStreamDropped)
        }

        fn fail_full(&mut self, reason: impl Into<String>, event_id: u64) {
            let reason = reason.into();
            if self
                .needs_full
                .as_ref()
                .is_none_or(|(_, existing_id)| event_id >= *existing_id)
            {
                self.needs_full = Some((reason, event_id));
            }
        }

        fn pending_count(&self) -> usize {
            self.dirty_dirs.len() + self.dirty_subtrees.len() + self.dirty_file_total
        }

        fn record_dir(&mut self, path: PathBuf, event_id: u64) {
            // FullHistory can replay older IDs. Preserve the highest fence
            // even when replacing a set of file events with one parent.
            let latest = self.dirty_files.remove(&path).map_or(event_id, |names| {
                self.dirty_file_total -= names.len();
                names.into_values().fold(event_id, u64::max)
            });
            let id = self.dirty_dirs.entry(path).or_default();
            *id = (*id).max(latest);
        }

        fn record_file(&mut self, parent: &Path, name: &std::ffi::OsStr, event_id: u64) {
            if let Some(id) = self.dirty_dirs.get_mut(parent) {
                *id = (*id).max(event_id);
                return;
            }
            let names = self.dirty_files.entry(parent.to_owned()).or_default();
            let id = names.entry(name.to_owned()).or_insert_with(|| {
                self.dirty_file_total += 1;
                event_id
            });
            *id = (*id).max(event_id);
            if names.len() > MAX_FILES_PER_DIR || self.dirty_file_total > MAX_DIRTY_FILES {
                self.record_dir(parent.to_owned(), event_id);
            }
        }

        fn record(&mut self, path: PathBuf, event_id: u64, flags: u32, roots: &[PathBuf]) {
            if flags & (FLAG_MUST_SCAN_SUBDIRS | FLAG_MOUNT | FLAG_UNMOUNT) != 0 {
                let id = self.dirty_subtrees.entry(path).or_default();
                *id = (*id).max(event_id);
            } else if let Some((parent, name)) =
                path.parent().zip(path.file_name()).filter(|(p, _)| {
                    flags & FLAG_ITEM_IS_DIR == 0 && roots.iter().any(|root| p.starts_with(root))
                })
            {
                if flags & (FLAG_ITEM_IS_HARDLINK | FLAG_ITEM_IS_LAST_HARDLINK) != 0 {
                    self.record_dir(parent.to_owned(), event_id);
                } else if flags & (FLAG_ITEM_IS_FILE | FLAG_ITEM_IS_SYMLINK) != 0 {
                    self.record_file(parent, name, event_id);
                } else {
                    self.record_dir(path, event_id);
                }
            } else {
                // A directory create, removal or rename is resolved against
                // the old tree to find the nearest surviving parent.
                self.record_dir(path, event_id);
            }
            if self.pending_count() > MAX_PENDING_PATHS {
                self.fail_full("FSEvents pending path limit was exceeded", event_id);
                self.dirty_dirs.clear();
                self.dirty_subtrees.clear();
                self.dirty_files.clear();
                self.dirty_file_total = 0;
                self.first_event_at_ms = 0;
                self.last_event_at_ms = 0;
            }
        }

        fn acknowledge_through(&mut self, event_id: u64) {
            self.dirty_files.retain(|_, names| {
                let before = names.len();
                names.retain(|_, id| *id > event_id);
                self.dirty_file_total -= before - names.len();
                !names.is_empty()
            });
            self.dirty_dirs.retain(|_, id| *id > event_id);
            self.dirty_subtrees.retain(|_, id| *id > event_id);
            if self.pending_count() == 0 {
                self.first_event_at_ms = 0;
                self.last_event_at_ms = 0;
            }
        }

        fn delta(&self, latest_event_id: u64) -> Delta {
            let dirty_subtrees = self
                .dirty_subtrees
                .keys()
                .filter(|path| {
                    !path
                        .ancestors()
                        .skip(1)
                        .any(|ancestor| self.dirty_subtrees.contains_key(ancestor))
                })
                .cloned()
                .collect::<BTreeSet<_>>();
            let dirty_dirs = self
                .dirty_dirs
                .keys()
                .filter(|path| {
                    !path
                        .ancestors()
                        .any(|ancestor| dirty_subtrees.contains(ancestor))
                })
                .cloned()
                .collect();
            // Keep covered entries in the live queue until commit. A
            // newer child must survive acknowledgment of an earlier parent.
            let dirty_files = self
                .dirty_files
                .iter()
                .filter(|(parent, _)| {
                    !self.dirty_dirs.contains_key(*parent)
                        && !parent.ancestors().any(|p| dirty_subtrees.contains(p))
                })
                .map(|(parent, names)| (parent.clone(), names.keys().cloned().collect()))
                .collect();
            Delta {
                dirty_dirs,
                dirty_files,
                dirty_subtrees,
                latest_event_id,
            }
        }
    }

    struct CallbackContext {
        roots: Vec<PathBuf>,
        state: Mutex<WatchState>,
        changed: Condvar,
        notify: Option<Arc<dyn Fn() + Send + Sync>>,
    }

    impl CallbackContext {
        fn lock(&self) -> MutexGuard<'_, WatchState> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn notify(&self) {
            if let Some(notify) = &self.notify {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| notify()));
            }
        }

        fn process(&self, raw_path: Option<&[u8]>, event_id: u64, flags: u32) {
            let mut state = self.lock();
            state.latest_event_id = state.latest_event_id.max(event_id);

            // Kernel loss can precede journal delivery. Only a live
            // user-space drop can safely be repaired by historical replay.
            if flags & FLAG_KERNEL_DROPPED != 0 {
                state.fail_full("FSEvents reported kernel event loss", event_id);
            } else if flags & FLAG_USER_DROPPED != 0 {
                if self.notify.is_some() {
                    state.live_stream_dropped = true;
                    let now = now_ms();
                    if state.first_event_at_ms == 0 {
                        state.first_event_at_ms = now;
                    }
                    state.last_event_at_ms = now;
                } else {
                    state.fail_full("FSEvents reported user-space event loss", event_id);
                }
            }
            if flags & FLAG_EVENT_IDS_WRAPPED != 0 {
                state.fail_full("FSEvents event IDs wrapped", event_id);
            }
            if flags & FLAG_ROOT_CHANGED != 0 {
                state.fail_full("FSEvents reported a watched-root change", event_id);
            }
            if state.live_stream_dropped {
                // Discard this queue only after replay commits. Additional
                // live events cannot repair it or postpone the retry.
                self.changed.notify_all();
                drop(state);
                self.notify();
                return;
            }
            if flags & FLAG_HISTORY_DONE != 0 {
                state.history_done = true;
                self.changed.notify_all();
                drop(state);
                self.notify();
                return;
            }

            let Some(raw_path) = raw_path else {
                if flags
                    & (FLAG_USER_DROPPED
                        | FLAG_KERNEL_DROPPED
                        | FLAG_EVENT_IDS_WRAPPED
                        | FLAG_ROOT_CHANGED)
                    == 0
                {
                    state.fail_full("FSEvents delivered an event without a path", event_id);
                }
                self.changed.notify_all();
                drop(state);
                self.notify();
                return;
            };
            let path = PathBuf::from(std::ffi::OsString::from_vec(raw_path.to_vec()));
            if let Some(barrier) = state.pending_barrier.as_mut() {
                if (barrier.file_path == path || barrier.dir_path == path)
                    && event_id > barrier.after_event_id
                {
                    barrier.seen = true;
                }
            }

            if super::super::internal_cache_path(&path) {
                self.changed.notify_all();
                drop(state);
                self.notify();
                return;
            }

            if !self.roots.iter().any(|root| path.starts_with(root)) {
                self.changed.notify_all();
                drop(state);
                self.notify();
                return;
            }

            // HistoryDone, barrier writes and cache traffic must not postpone
            // the quiet deadline for pending user changes.
            let now = now_ms();
            if state.pending_count() == 0 {
                state.first_event_at_ms = now;
            }
            state.last_event_at_ms = now;
            state.record(path, event_id, flags, &self.roots);
            self.changed.notify_all();
            drop(state);
            self.notify();
        }

        #[cfg(test)]
        fn barrier_seen(&self, path: &Path) -> bool {
            self.lock()
                .pending_barrier
                .as_ref()
                .is_some_and(|barrier| barrier.file_path == path && barrier.seen)
        }

        fn set_barrier(&self, path: Option<(PathBuf, u64)>) {
            self.lock().pending_barrier = path.and_then(|(file_path, after_event_id)| {
                Some(BarrierProgress {
                    dir_path: file_path.parent()?.to_owned(),
                    file_path,
                    after_event_id,
                    seen: false,
                })
            });
        }
    }

    unsafe extern "C" fn rust_fsevents_callback(
        raw_context: *mut c_void,
        raw_path: *const c_char,
        event_id: u64,
        flags: u32,
    ) {
        if raw_context.is_null() {
            return;
        }
        // SAFETY: The boxed CallbackContext remains alive until stream destruction
        // has stopped and drained the serial callback queue.
        let context = unsafe { &*(raw_context as *const CallbackContext) };
        let path = if raw_path.is_null() {
            None
        } else {
            // SAFETY: CoreServices supplies a NUL-terminated path for file events.
            Some(unsafe { CStr::from_ptr(raw_path) }.to_bytes())
        };
        context.process(path, event_id, flags);
    }

    struct NativeStream(NonNull<c_void>);

    // FSEventStreamFlushSync is thread-safe; all callback mutation is serialized
    // by the stream's private serial GCD queue.
    unsafe impl Send for NativeStream {}
    unsafe impl Sync for NativeStream {}

    impl NativeStream {
        fn create(
            paths: &[PathBuf],
            since_event_id: u64,
            latency: f64,
            context: &CallbackContext,
        ) -> Result<Self, String> {
            let c_paths = paths
                .iter()
                .map(|path| {
                    CString::new(path.as_os_str().as_bytes())
                        .map_err(|_| format!("FSEvents path contains NUL: {}", path.display()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let pointers = c_paths.iter().map(|path| path.as_ptr()).collect::<Vec<_>>();
            // SAFETY: All path strings and the callback context stay alive for the
            // duration of stream creation; C copies paths into a CFArray.
            let raw = unsafe {
                cublet_fsevents_stream_create(
                    pointers.as_ptr(),
                    pointers.len(),
                    since_event_id,
                    latency,
                    context as *const CallbackContext as *mut c_void,
                    rust_fsevents_callback,
                )
            };
            NonNull::new(raw)
                .map(Self)
                .ok_or_else(|| "Could not start the native FSEvents stream".into())
        }

        fn flush_sync(&self) {
            // SAFETY: The handle remains owned by `self` and destroyed only in Drop.
            unsafe { cublet_fsevents_stream_flush_sync(self.0.as_ptr()) };
        }
    }

    impl Drop for NativeStream {
        fn drop(&mut self) {
            // SAFETY: This stream handle is uniquely owned by NativeStream.
            unsafe { cublet_fsevents_stream_destroy(self.0.as_ptr()) };
        }
    }

    pub(super) fn catch_up_since(
        roots: &[PathBuf],
        since_event_id: u64,
        barrier_dir: Option<&Path>,
        timeout: Duration,
    ) -> CatchUpResult {
        let guarded = match capture_roots(roots, barrier_dir) {
            Ok(guarded) => guarded,
            Err(reason) => return fallback(reason),
        };
        let initial_event_id = current_event_id();
        if initial_event_id < since_event_id {
            return fallback("FSEvents event IDs wrapped or moved backwards".into());
        }

        let barrier_path = match guarded.barrier_dir.as_deref() {
            Some(directory) => match unique_barrier_path(directory) {
                Ok(path) => Some(path),
                Err(reason) => return fallback(reason),
            },
            None => None,
        };
        let context = Box::new(CallbackContext {
            roots: guarded.roots.clone(),
            state: Mutex::new(WatchState::default()),
            changed: Condvar::new(),
            notify: None,
        });
        let stream = match NativeStream::create(
            &guarded.stream_paths,
            since_event_id,
            ONE_SHOT_LATENCY_SECONDS,
            &context,
        ) {
            Ok(stream) => stream,
            Err(reason) => return fallback(reason),
        };

        let barrier = barrier_path.clone().map(|path| (path, current_event_id()));
        context.set_barrier(barrier);
        if let Some(path) = barrier_path.as_deref() {
            if let Err(reason) = create_and_remove_barrier(path) {
                return fallback(reason);
            }
        }

        let deadline = Instant::now() + timeout;
        if barrier_path.is_some() {
            stream.flush_sync();
        }
        match wait_until_ready(&context, barrier_path.as_deref(), deadline) {
            WaitOutcome::Ready => {}
            WaitOutcome::Failed(result) => return result,
            WaitOutcome::TimedOut => {
                return fallback(if barrier_path.is_some() {
                    "FSEvents timed out before HistoryDone and its barrier event".into()
                } else {
                    "FSEvents timed out before HistoryDone".into()
                })
            }
        }
        if barrier_path.is_none() {
            stream.flush_sync();
        }
        if Instant::now() >= deadline {
            return fallback("FSEvents flush timed out".into());
        }
        if let Err(reason) = guarded.validate_unchanged() {
            return fallback(reason);
        }
        let state = context.lock();
        if let Some((reason, _)) = &state.needs_full {
            return fallback(reason.clone());
        }
        let latest_event_id = state.latest_event_id.max(since_event_id);
        CatchUpResult::Delta(state.delta(latest_event_id))
    }

    pub(super) struct LiveWatcher {
        guarded: GuardedRoots,
        stream: NativeStream,
        context: Box<CallbackContext>,
        since_event_id: u64,
        drain_lock: Mutex<()>,
    }

    impl LiveWatcher {
        pub(super) fn start(
            roots: &[PathBuf],
            since_event_id: u64,
            barrier_dir: Option<&Path>,
            notify: Arc<dyn Fn() + Send + Sync>,
        ) -> Result<Self, String> {
            let guarded = capture_roots(roots, barrier_dir)?;
            let initial_event_id = current_event_id();
            if initial_event_id < since_event_id {
                return Err("FSEvents event IDs wrapped or moved backwards".into());
            }
            let context = Box::new(CallbackContext {
                roots: guarded.roots.clone(),
                state: Mutex::new(WatchState::default()),
                changed: Condvar::new(),
                notify: Some(notify),
            });
            let stream = NativeStream::create(
                &guarded.stream_paths,
                since_event_id,
                LIVE_LATENCY_SECONDS,
                &context,
            )?;
            Ok(Self {
                guarded,
                context,
                stream,
                since_event_id,
                drain_lock: Mutex::new(()),
            })
        }

        pub(super) fn drain_with_barrier(&self, timeout: Duration) -> CatchUpResult {
            let _drain = self
                .drain_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Err(reason) = self.guarded.validate_unchanged() {
                self.context
                    .lock()
                    .fail_full(reason.clone(), current_event_id());
                return fallback(reason);
            }
            if let Some(result) = self.context.lock().interruption() {
                return result;
            }
            let barrier_path = match self.guarded.barrier_dir.as_deref() {
                Some(directory) => match unique_barrier_path(directory) {
                    Ok(path) => Some(path),
                    Err(reason) => {
                        self.context
                            .lock()
                            .fail_full(reason.clone(), current_event_id());
                        return fallback(reason);
                    }
                },
                None => None,
            };
            self.context
                .set_barrier(barrier_path.clone().map(|p| (p, current_event_id())));
            if let Some(path) = barrier_path.as_deref() {
                if let Err(reason) = create_and_remove_barrier(path) {
                    self.context
                        .lock()
                        .fail_full(reason.clone(), current_event_id());
                    self.context.set_barrier(None);
                    return fallback(reason);
                }
            }

            let deadline = Instant::now() + timeout;
            if barrier_path.is_some() {
                self.stream.flush_sync();
            }
            match wait_until_ready(&self.context, barrier_path.as_deref(), deadline) {
                WaitOutcome::Ready => {}
                WaitOutcome::Failed(result) => {
                    self.context.set_barrier(None);
                    return result;
                }
                WaitOutcome::TimedOut => {
                    let reason = if barrier_path.is_some() {
                        "FSEvents timed out before HistoryDone and its barrier event"
                    } else {
                        "FSEvents timed out before HistoryDone"
                    }
                    .to_string();
                    self.context
                        .lock()
                        .fail_full(reason.clone(), current_event_id());
                    self.context.set_barrier(None);
                    return fallback(reason);
                }
            }
            self.context.set_barrier(None);
            if barrier_path.is_none() {
                self.stream.flush_sync();
            }
            if Instant::now() >= deadline {
                return fallback("FSEvents flush timed out".into());
            }
            if let Err(reason) = self.guarded.validate_unchanged() {
                self.context
                    .lock()
                    .fail_full(reason.clone(), current_event_id());
                return fallback(reason);
            }
            let state = self.context.lock();
            if let Some(result) = state.interruption() {
                return result;
            }
            let latest_event_id = state.latest_event_id.max(self.since_event_id);
            CatchUpResult::Delta(state.delta(latest_event_id))
        }

        pub(super) fn status(&self) -> WatchStatus {
            self.context.lock().status()
        }

        pub(super) fn fail_full(&self, reason: String) {
            let mut state = self.context.lock();
            let latest_event_id = state.latest_event_id;
            state.fail_full(reason, latest_event_id);
            self.context.changed.notify_all();
        }

        pub(super) fn acknowledge_through(&self, event_id: u64) {
            self.context.lock().acknowledge_through(event_id);
        }
    }

    enum WaitOutcome {
        Ready,
        Failed(CatchUpResult),
        TimedOut,
    }

    fn wait_until_ready(
        context: &CallbackContext,
        barrier_path: Option<&Path>,
        deadline: Instant,
    ) -> WaitOutcome {
        let mut state = context.lock();
        loop {
            if let Some(result) = state.interruption() {
                return WaitOutcome::Failed(result);
            }
            let barrier_ready = barrier_path.is_none_or(|path| {
                state
                    .pending_barrier
                    .as_ref()
                    .is_some_and(|barrier| barrier.file_path == path && barrier.seen)
            });
            if state.history_done && barrier_ready {
                return WaitOutcome::Ready;
            }
            let now = Instant::now();
            if now >= deadline {
                return WaitOutcome::TimedOut;
            }
            let wait = deadline.saturating_duration_since(now);
            let result = context.changed.wait_timeout(state, wait);
            state = match result {
                Ok((state, timeout)) => {
                    if timeout.timed_out() {
                        return WaitOutcome::TimedOut;
                    }
                    state
                }
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
    }

    fn unique_barrier_path(directory: &Path) -> Result<PathBuf, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..32 {
            let sequence = BARRIER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let name = format!(
                ".cublet-fsevents-barrier-{}-{nanos}-{sequence}",
                std::process::id()
            );
            let path = directory.join(name);
            if !path.exists() {
                return Ok(path);
            }
        }
        Err("Could not create a unique FSEvents barrier path".into())
    }

    fn create_and_remove_barrier(path: &Path) -> Result<(), String> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| {
                format!("Cannot create FSEvents barrier {}: {error}", path.display())
            })?;
        drop(file);
        fs::remove_file(path)
            .map_err(|error| format!("Cannot unlink FSEvents barrier {}: {error}", path.display()))
    }

    fn fallback(reason: String) -> CatchUpResult {
        CatchUpResult::FallbackFull { reason }
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn context(roots: Vec<PathBuf>) -> CallbackContext {
            CallbackContext {
                roots,
                state: Mutex::new(WatchState::default()),
                changed: Condvar::new(),
                notify: None,
            }
        }

        fn event(context: &CallbackContext, path: Option<&Path>, id: u64, flags: u32) {
            context.process(path.map(|path| path.as_os_str().as_bytes()), id, flags);
        }

        #[test]
        fn synthetic_events_classify_directories_and_subtrees() {
            let root = PathBuf::from("/tmp/fsevents-test-root");
            let context = context(vec![root.clone()]);
            event(&context, Some(&root.join("child")), 12, 0);
            // A normal directory event represents a direct change to that directory.
            event(&context, Some(&root), 13, 0);
            event(
                &context,
                Some(&root.join("overflow")),
                14,
                FLAG_MUST_SCAN_SUBDIRS,
            );
            event(&context, Some(&root.join("mounted")), 15, FLAG_MOUNT);
            event(&context, Some(&root.join("unmounted")), 16, FLAG_UNMOUNT);

            let state = context.lock();
            let delta = state.delta(16);
            assert!(delta.dirty_dirs.contains(&root.join("child")));
            assert!(delta.dirty_dirs.contains(&root));
            assert!(delta.dirty_subtrees.contains(&root.join("overflow")));
            assert!(delta.dirty_subtrees.contains(&root.join("mounted")));
            assert!(delta.dirty_subtrees.contains(&root.join("unmounted")));
        }

        #[test]
        fn synthetic_subtree_pruning_and_dedup_are_component_aware() {
            let root = PathBuf::from("/tmp/fsevents-test-root");
            let context = context(vec![root.clone()]);
            event(&context, Some(&root.join("a")), 5, FLAG_MUST_SCAN_SUBDIRS);
            event(
                &context,
                Some(&root.join("a/child")),
                6,
                FLAG_MUST_SCAN_SUBDIRS,
            );
            event(&context, Some(&root.join("a")), 7, 0);
            event(&context, Some(&root.join("ab")), 8, 0);
            event(&context, Some(&root.join("ab")), 9, 0);

            let delta = context.lock().delta(9);
            assert_eq!(delta.dirty_subtrees, BTreeSet::from([root.join("a")]));
            assert_eq!(delta.dirty_dirs, BTreeSet::from([root.join("ab")]));
        }

        #[test]
        fn overlapping_history_keeps_older_paths_without_rewinding_duplicates() {
            let root = PathBuf::from("/tmp/fsevents-test-root");
            let context = context(vec![root.clone()]);
            let newer = root.join("newer");
            let older = root.join("older");
            event(&context, Some(&newer), 51, 0);
            event(&context, Some(&older), 47, FLAG_MUST_SCAN_SUBDIRS);
            event(&context, Some(&newer), 48, 0);
            event(&context, Some(&older), 47, FLAG_MUST_SCAN_SUBDIRS);
            let mut state = context.lock();
            assert_eq!(state.latest_event_id, 51);
            let delta = state.delta(state.latest_event_id);
            assert_eq!(delta.dirty_dirs, BTreeSet::from([newer.clone()]));
            assert_eq!(delta.dirty_subtrees, BTreeSet::from([older]));
            state.acknowledge_through(50);
            assert_eq!(state.dirty_dirs.get(&newer), Some(&51));
            assert!(state.dirty_subtrees.is_empty());
        }

        #[test]
        fn debounce_clock_excludes_cache_out_of_scope_and_history_events() {
            let cache = super::super::super::internal_cache_paths().first().unwrap();
            let root = PathBuf::from("/tmp/fsevents-test-root");
            let context = context(vec![root.clone(), cache.clone()]);
            let ignored = || {
                event(&context, Some(&cache.join("events")), 62, 0);
                event(&context, Some(Path::new("/tmp/unrelated")), 63, 0);
                event(&context, None, 64, FLAG_HISTORY_DONE);
            };
            ignored();
            {
                let state = context.lock();
                assert_eq!((state.first_event_at_ms, state.last_event_at_ms), (0, 0));
            }
            event(&context, Some(&root), 65, 0);
            {
                let mut state = context.lock();
                assert!(state.first_event_at_ms > 0);
                assert_eq!(state.first_event_at_ms, state.last_event_at_ms);
                // Use past times so this test does not depend on clock precision.
                state.first_event_at_ms = 1;
                state.last_event_at_ms = 2;
            }
            ignored();
            {
                let state = context.lock();
                assert_eq!((state.first_event_at_ms, state.last_event_at_ms), (1, 2));
            }
            event(
                &context,
                Some(&root.join("child")),
                66,
                FLAG_MUST_SCAN_SUBDIRS,
            );
            let mut state = context.lock();
            state.acknowledge_through(65);
            assert_eq!(state.first_event_at_ms, 1);
            assert!(state.last_event_at_ms > 2);
            state.acknowledge_through(66);
            assert_eq!((state.first_event_at_ms, state.last_event_at_ms), (0, 0));
        }

        #[test]
        fn live_user_dropped_replays_history_and_discards_stream() {
            let root = PathBuf::from("/tmp/fsevents-replay");
            let mut live = context(vec![root.clone()]);
            live.notify = Some(Arc::new(|| {}));
            event(&live, None, 40, FLAG_USER_DROPPED | FLAG_MUST_SCAN_SUBDIRS);
            let WaitOutcome::Failed(gap) = wait_until_ready(&live, None, Instant::now()) else {
                panic!("live loss should immediately wake the drain");
            };
            assert!(live.lock().needs_full.is_none());
            let history = context(vec![root.clone()]);
            let (result, reuse) = reconcile(
                Some(gap.clone()),
                || {
                    event(&history, Some(&root), 39, 0);
                    event(&history, None, 42, FLAG_HISTORY_DONE);
                    CatchUpResult::Delta(history.lock().delta(42))
                },
                || live.lock().status().needs_full,
            );
            assert!(!reuse);
            assert!(
                matches!(result, CatchUpResult::Delta(d) if d.latest_event_id == 42 && d.dirty_dirs.contains(&root))
            );
            let (failed, _) = reconcile(
                Some(gap),
                || {
                    event(&history, None, 43, FLAG_USER_DROPPED);
                    history.lock().interruption().unwrap()
                },
                || live.lock().status().needs_full,
            );
            assert!(matches!(failed, CatchUpResult::FallbackFull { .. }));
            event(&live, None, 0, FLAG_ROOT_CHANGED);
            assert!(matches!(
                live.lock().interruption(),
                Some(CatchUpResult::FallbackFull { .. })
            ));
        }

        #[test]
        fn terminal_live_event_during_replay_rejects_successful_history() {
            for terminal in [
                FLAG_KERNEL_DROPPED,
                FLAG_ROOT_CHANGED,
                FLAG_EVENT_IDS_WRAPPED,
            ] {
                let root = PathBuf::from("/tmp/fsevents-replay-race");
                let mut live = context(vec![root.clone()]);
                live.notify = Some(Arc::new(|| {}));
                event(&live, None, 40, FLAG_USER_DROPPED);
                let gap = live.lock().interruption();
                assert_eq!(gap, Some(CatchUpResult::LiveStreamDropped));
                assert!(!live.lock().status().needs_full);
                let (result, reuse) = reconcile(
                    gap,
                    || {
                        let history = context(vec![root.clone()]);
                        event(&history, Some(&root), 41, 0);
                        event(&live, None, 0, terminal);
                        event(&history, None, 42, FLAG_HISTORY_DONE);
                        let delta = history.lock().delta(42);
                        CatchUpResult::Delta(delta)
                    },
                    || live.lock().status().needs_full,
                );
                assert!(!reuse);
                assert!(matches!(result, CatchUpResult::FallbackFull { .. }));
            }
        }

        #[test]
        fn kernel_drop_always_requires_full_scan_even_on_a_live_stream() {
            for live in [false, true] {
                for flags in [FLAG_KERNEL_DROPPED, FLAG_KERNEL_DROPPED | FLAG_USER_DROPPED] {
                    let mut stream = context(vec![PathBuf::from("/tmp/fsevents-loss")]);
                    if live {
                        stream.notify = Some(Arc::new(|| {}));
                    }
                    event(&stream, None, 40, flags | FLAG_MUST_SCAN_SUBDIRS);
                    let WaitOutcome::Failed(gap) = wait_until_ready(&stream, None, Instant::now())
                    else {
                        panic!("kernel loss should immediately wake the drain");
                    };
                    let (result, _) = reconcile(
                        Some(gap),
                        || panic!("must not replay kernel loss"),
                        || stream.lock().status().needs_full,
                    );
                    assert_eq!(
                        result,
                        fallback("FSEvents reported kernel event loss".into())
                    );
                    assert!(!stream.lock().live_stream_dropped);
                }
            }
        }

        #[test]
        fn synthetic_loss_wrap_and_root_change_fail_closed() {
            for (flags, expected) in [
                (FLAG_USER_DROPPED, "user-space event loss"),
                (FLAG_KERNEL_DROPPED, "kernel event loss"),
                (FLAG_EVENT_IDS_WRAPPED, "event IDs wrapped"),
                (FLAG_ROOT_CHANGED, "watched-root change"),
            ] {
                let root = PathBuf::from("/tmp/fsevents-test-root");
                let context = context(vec![root.clone()]);
                event(&context, Some(&root), 20, flags);
                assert!(context
                    .lock()
                    .needs_full
                    .as_ref()
                    .unwrap()
                    .0
                    .contains(expected));
            }

            let root = PathBuf::from("/tmp/fsevents-test-root");
            let context = context(vec![root]);
            event(&context, None, 0, FLAG_ROOT_CHANGED | FLAG_HISTORY_DONE);
            assert!(matches!(
                wait_until_ready(&context, None, Instant::now() + Duration::from_secs(1)),
                WaitOutcome::Failed(_)
            ));
        }

        #[test]
        fn barrier_accepts_marker_or_parent_only_after_fence_and_history() {
            let dir = PathBuf::from("/tmp/fsevents-barrier");
            let marker = dir.join("unique");
            for (path, flags) in [(&marker, FLAG_ITEM_IS_FILE), (&dir, 0)] {
                let context = context(vec![PathBuf::from("/tmp/fsevents-root")]);
                context.set_barrier(Some((marker.clone(), 30)));
                event(&context, Some(path), 30, flags);
                event(&context, Some(&dir.join("other")), 31, FLAG_ITEM_IS_FILE);
                assert!(!context.barrier_seen(&marker));
                event(&context, Some(path), 32, flags);
                assert!(context.barrier_seen(&marker));
                assert!(matches!(
                    wait_until_ready(&context, Some(&marker), Instant::now()),
                    WaitOutcome::TimedOut
                ));
                event(&context, None, 33, FLAG_HISTORY_DONE);
                assert!(matches!(
                    wait_until_ready(&context, Some(&marker), Instant::now()),
                    WaitOutcome::Ready
                ));
                assert_eq!(context.lock().pending_count(), 0);
            }
        }

        #[test]
        fn file_events_preserve_names_ack_fences_and_subtree_precedence() {
            let root = PathBuf::from("/tmp/fsevents-leaves");
            let events = context(vec![root.clone()]);
            let parent = root.join("a");
            let symlink = OsString::from_vec(vec![b's', 0xff]);
            event(&events, Some(&parent.join("data")), 13, FLAG_ITEM_IS_FILE);
            event(&events, Some(&parent.join("data")), 10, FLAG_ITEM_IS_FILE);
            event(
                &events,
                Some(&parent.join(&symlink)),
                12,
                FLAG_ITEM_IS_SYMLINK,
            );
            let mut state = events.lock();
            assert!(state.first_event_at_ms > 0);
            assert_eq!(state.pending_count(), 2);
            assert_eq!(
                state.delta(13).dirty_files[&parent],
                BTreeSet::from([OsString::from("data"), symlink])
            );
            state.acknowledge_through(12);
            assert_eq!(state.pending_count(), 1);
            assert!(state.first_event_at_ms > 0);
            drop(state);

            event(
                &events,
                Some(&parent),
                12,
                FLAG_ITEM_IS_FILE | FLAG_MUST_SCAN_SUBDIRS,
            );
            event(&events, Some(&root.join("ab/data")), 13, FLAG_ITEM_IS_FILE);
            let mut state = events.lock();
            let delta = state.delta(13);
            assert_eq!(delta.dirty_subtrees, BTreeSet::from([parent.clone()]));
            assert_eq!(
                delta.dirty_files.keys().collect::<Vec<_>>(),
                [&root.join("ab")]
            );
            state.acknowledge_through(12);
            assert!(state.delta(13).dirty_files.contains_key(&parent));
            state.acknowledge_through(13);
            assert_eq!(state.pending_count(), 0);
            assert_eq!((state.first_event_at_ms, state.last_event_at_ms), (0, 0));
        }

        #[test]
        fn hardlinks_directories_and_ambiguous_events_collapse_with_newest_id() {
            let root = PathBuf::from("/tmp/fsevents-collapse");
            let dir = root.join("child");
            for (path, flags) in [
                (dir.join("link"), FLAG_ITEM_IS_HARDLINK | FLAG_ITEM_IS_FILE),
                (dir.join("link"), FLAG_ITEM_IS_LAST_HARDLINK),
                (dir.clone(), FLAG_ITEM_IS_DIR | FLAG_ITEM_IS_FILE),
                (dir.clone(), FLAG_ITEM_IS_DIR | FLAG_ITEM_IS_HARDLINK),
                (dir.clone(), 0),
            ] {
                let events = context(vec![root.clone()]);
                event(&events, Some(&dir.join("data")), 21, FLAG_ITEM_IS_FILE);
                event(&events, Some(&path), 20, flags);
                {
                    let state = events.lock();
                    assert!(state.dirty_files.is_empty());
                    assert_eq!(state.dirty_file_total, 0);
                    assert_eq!(state.dirty_dirs[&dir], 21);
                }
                event(&events, Some(&dir.join("later")), 23, FLAG_ITEM_IS_SYMLINK);
                let mut state = events.lock();
                state.acknowledge_through(22);
                assert_eq!(state.dirty_dirs[&dir], 23);
                assert!(state.delta(23).dirty_files.is_empty());
            }
            let events = context(vec![root.clone()]);
            event(&events, Some(&root), 3, FLAG_ITEM_IS_FILE);
            assert_eq!(events.lock().delta(3).dirty_dirs, BTreeSet::from([root]));
        }

        #[test]
        fn directory_lifecycle_keeps_both_rename_paths_for_tree_resolution() {
            const CREATED: u32 = 0x100;
            const REMOVED: u32 = 0x200;
            const RENAMED: u32 = 0x800;
            let root = PathBuf::from("/tmp/fsevents-directory");
            let source = root.join("source");
            let target = root.join("target");
            let events = context(vec![root.clone()]);
            event(&events, Some(&source), 1, CREATED | FLAG_ITEM_IS_DIR);
            event(&events, Some(&source.join("file")), 2, FLAG_ITEM_IS_FILE);
            let created = events.lock().delta(2);
            assert_eq!(created.dirty_dirs, BTreeSet::from([source.clone()]));
            assert!(created.dirty_files.is_empty());
            events.lock().acknowledge_through(2);
            event(&events, Some(&source), 3, RENAMED | FLAG_ITEM_IS_DIR);
            event(&events, Some(&target), 4, RENAMED | FLAG_ITEM_IS_DIR);
            let moved = events.lock().delta(4);
            assert_eq!(moved.dirty_dirs, BTreeSet::from([source, target.clone()]));
            events.lock().acknowledge_through(4);
            event(
                &events,
                Some(&target.join("file")),
                5,
                REMOVED | FLAG_ITEM_IS_FILE,
            );
            event(&events, Some(&target), 6, REMOVED | FLAG_ITEM_IS_DIR);
            let deleted = events.lock().delta(6);
            assert_eq!(deleted.dirty_dirs, BTreeSet::from([target]));
            assert!(deleted.dirty_files.is_empty());
        }

        #[test]
        fn global_pending_cap_counts_file_names_and_clears_all_queues() {
            let root = PathBuf::from("/tmp/fsevents-limit");
            let mut state = WatchState::default();
            state.dirty_dirs = (0..MAX_PENDING_PATHS - 2)
                .map(|n| (root.join(n.to_string()), 1))
                .collect();
            state.record(
                root.join("dir"),
                2,
                FLAG_MUST_SCAN_SUBDIRS,
                std::slice::from_ref(&root),
            );
            state.record(
                root.join("one"),
                3,
                FLAG_ITEM_IS_FILE,
                std::slice::from_ref(&root),
            );
            assert_eq!(state.pending_count(), MAX_PENDING_PATHS);
            assert!(state.needs_full.is_none());
            state.record(
                root.join("two"),
                4,
                FLAG_ITEM_IS_FILE,
                std::slice::from_ref(&root),
            );
            assert!(state.needs_full.is_some());
            assert_eq!(state.pending_count(), 0);
            assert!(state.dirty_files.is_empty());
        }

        #[test]
        fn file_event_limits_collapse_only_the_overflowing_parent() {
            let root = PathBuf::from("/tmp/fsevents-bounds");
            let mut state = WatchState::default();
            let fill = |state: &mut WatchState, parent: &Path| {
                for i in 0..MAX_FILES_PER_DIR {
                    state.record_file(parent, &OsString::from(i.to_string()), 100 + i as u64);
                }
            };
            let first = root.join("first");
            fill(&mut state, &first);
            assert_eq!(state.dirty_file_total, 512);
            state.record_file(&first, std::ffi::OsStr::new("extra"), 1);
            assert_eq!(state.dirty_dirs[&first], 611);
            assert_eq!(state.dirty_file_total, 0);
            for i in 0..MAX_DIRTY_FILES / MAX_FILES_PER_DIR {
                fill(&mut state, &root.join(i.to_string()));
            }
            assert_eq!(state.dirty_file_total, 32_768);
            let overflow = root.join("overflow");
            state.record_file(&overflow, std::ffi::OsStr::new("extra"), 99);
            assert_eq!(state.dirty_dirs[&overflow], 99);
            assert_eq!(state.dirty_file_total, MAX_DIRTY_FILES);
            assert_eq!(state.pending_count(), MAX_DIRTY_FILES + 2);
            assert!(state.needs_full.is_none());
            state.acknowledge_through(611);
            assert_eq!(state.pending_count(), 0);
        }

        #[test]
        fn acknowledge_through_preserves_later_change_to_same_directory() {
            let root = PathBuf::from("/tmp/fsevents-test-root");
            let context = context(vec![root.clone()]);
            let directory = root.join("nested");
            event(&context, Some(&directory), 41, 0);
            event(&context, Some(&directory), 43, 0);
            context.lock().acknowledge_through(41);
            let state = context.lock();
            assert_eq!(state.dirty_dirs.get(&directory), Some(&43));
            assert_eq!(state.delta(43).dirty_dirs, BTreeSet::from([directory]));
        }

        #[test]
        fn full_scan_state_is_not_cleared_by_delta_acknowledgement() {
            let root = PathBuf::from("/tmp/fsevents-test-root");
            let context = context(vec![root.clone()]);
            event(&context, Some(&root), 0, FLAG_ROOT_CHANGED);
            context.lock().acknowledge_through(100);
            assert!(context.lock().needs_full.is_some());
        }

        #[test]
        fn live_watcher_is_send_and_sync() {
            fn assert_send_sync<T: Send + Sync>() {}
            assert_send_sync::<LiveWatcher>();
        }

        #[test]
        fn macos_real_fsevents_probe_and_catchup() {
            use std::os::unix::fs::MetadataExt;

            let base = fs::canonicalize(std::env::temp_dir())
                .unwrap_or_else(|_| std::env::temp_dir())
                .join(format!(
                    "cublet-fsevents-real-{}-{}",
                    std::process::id(),
                    now_ms()
                ));
            let root = base.join("root");
            let barrier = base.join("barrier");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir_all(&barrier).unwrap();
            let dev = fs::metadata(&root).unwrap().dev();
            let Some(uuid) = volume_uuid_for_dev(dev) else {
                eprintln!(
                    "FSEvents real test unavailable: FSEventsCopyUUIDForDevice returned NULL"
                );
                assert!(matches!(
                    catch_up_since(
                        &[root.clone()],
                        current_event_id(),
                        Some(&barrier),
                        Duration::from_millis(100)
                    ),
                    CatchUpResult::FallbackFull { .. }
                ));
                let _ = fs::remove_dir_all(&base);
                return;
            };
            let cursor = current_event_id();
            eprintln!("FSEvents real test probe: event_id={cursor}, volume_uuid={uuid}");
            fs::write(root.join("native-event"), b"event").unwrap();
            let result = catch_up_since(
                &[root.clone()],
                cursor,
                Some(&barrier),
                Duration::from_secs(5),
            );
            let CatchUpResult::Delta(delta) = result else {
                panic!("FSEvents UUID was available but catch-up failed: {result:?}");
            };
            // FullHistory may also replay creation of the root, which
            // legitimately subsumes its direct file events.
            assert!(
                delta.dirty_dirs.contains(&root)
                    || delta
                        .dirty_files
                        .get(&root)
                        .is_some_and(|names| names.contains(std::ffi::OsStr::new("native-event")))
            );
            assert!(delta.latest_event_id >= cursor);

            let notifications = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let notify_count = notifications.clone();
            let watcher = LiveWatcher::start(
                &[root.clone()],
                delta.latest_event_id,
                Some(&barrier),
                Arc::new(move || {
                    notify_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }),
            )
            .expect("FSEvents UUID was available but the live stream did not start");
            let drain = || {
                let result = watcher.drain_with_barrier(Duration::from_secs(5));
                let CatchUpResult::Delta(delta) = result else {
                    panic!("FSEvents live drain failed: {result:?}");
                };
                watcher.acknowledge_through(delta.latest_event_id);
                delta
            };
            // Clear the historical chunk before asserting exact leaf delivery.
            drain();
            fs::write(root.join("live-event"), b"event").unwrap();
            let live = drain();
            assert!(
                live.dirty_files
                    .get(&root)
                    .is_some_and(|names| names.contains(std::ffi::OsStr::new("live-event"))),
                "{live:?}"
            );
            assert!(live.latest_event_id >= delta.latest_event_id);
            assert!(notifications.load(std::sync::atomic::Ordering::Relaxed) > 0);
            let created = root.join("created");
            let renamed = root.join("renamed");
            fs::create_dir(&created).unwrap();
            let creation = drain();
            assert!(creation.dirty_dirs.contains(&created), "{creation:?}");
            fs::rename(&created, &renamed).unwrap();
            let movement = drain();
            assert!(
                movement.dirty_dirs.contains(&created) && movement.dirty_dirs.contains(&renamed),
                "{movement:?}"
            );
            fs::remove_dir(&renamed).unwrap();
            let removal = drain();
            assert!(removal.dirty_dirs.contains(&renamed), "{removal:?}");
            watcher.fail_full("Reconciliation failed".into());
            watcher.acknowledge_through(live.latest_event_id);
            assert!(watcher.status().needs_full);
            assert_eq!(
                watcher.drain_with_barrier(Duration::from_secs(5)),
                fallback("Reconciliation failed".into())
            );
            drop(watcher);
            let _ = fs::remove_dir_all(&base);
        }
    }
}
