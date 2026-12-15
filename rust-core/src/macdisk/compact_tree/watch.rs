use super::*;

struct Active {
    watcher: Arc<fsevents::LiveWatcher>,
    roots: Vec<PathBuf>,
    protected: bool,
    scan_id: String,
    method: String,
    synced: u64,
}
static LAST: Mutex<Option<Status>> = Mutex::new(None);
static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);
static THREAD: OnceLock<std::thread::Thread> = OnceLock::new();
static GENERATION: AtomicUsize = AtomicUsize::new(0);
fn notify() {
    if let Some(t) = THREAD.get() {
        t.unpark();
    }
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(in crate::macdisk) struct Status {
    watching: bool,
    scan_id: String,
    roots: Vec<PathBuf>,
    allow_protected: bool,
    dirty_count: usize,
    last_synced_at_ms: u64,
    last_scan_method: String,
    auto_synced_generation: usize,
}
pub(in crate::macdisk) fn watch_status() -> Status {
    let guard = ACTIVE.lock().unwrap();
    let Some(a) = guard.as_ref() else {
        return LAST.lock().unwrap().clone().unwrap_or_default();
    };
    let status = a.watcher.status();
    Status {
        watching: !status.needs_full,
        scan_id: a.scan_id.clone(),
        roots: a.roots.clone(),
        allow_protected: a.protected,
        dirty_count: status.dirty_count,
        last_synced_at_ms: a.synced,
        last_scan_method: a.method.clone(),
        auto_synced_generation: GENERATION.load(Ordering::Acquire),
    }
}
pub(super) fn watcher(id: &str) -> Option<Arc<fsevents::LiveWatcher>> {
    ACTIVE
        .lock()
        .ok()?
        .as_ref()
        .filter(|a| a.scan_id == id)
        .map(|a| a.watcher.clone())
}
pub(in crate::macdisk) fn still_watching(id: &str) -> bool {
    watcher(id).is_some_and(|w| !w.status().needs_full)
}

pub(in crate::macdisk) fn fail_full(id: &str, reason: String) {
    // Keep the failure on this exact generation until a new scan replaces
    // it. Reopening its cached snapshot must not restart the same retry loop.
    let guard = ACTIVE.lock().unwrap();
    if let Some(a) = guard.as_ref().filter(|a| a.scan_id == id) {
        a.watcher.fail_full(reason);
        notify();
    }
}

pub(super) fn retire(source: &str) {
    let mut guard = ACTIVE.lock().unwrap();
    if guard.as_ref().is_some_and(|a| a.scan_id == source) {
        *guard = None;
        *LAST.lock().unwrap() = None;
        notify();
    }
}

pub(super) fn install(run: &Run, tree: &CompactTree, method: &str) {
    if !enabled() || (run.compact.inspection && method != "cached") {
        return;
    }
    let m = &tree.meta;
    let mut guard = ACTIVE.lock().unwrap();
    if guard.as_ref().is_some_and(|a| a.scan_id == m.scan_id) {
        return;
    }
    // A reopened cached run can itself have originated in the background.
    // Announce only a fresh publication, under the same lock as its scan ID.
    if method == "incremental"
        && run.compact.background.is_some()
        && run.finalized.load(Ordering::Acquire)
    {
        GENERATION.fetch_add(1, Ordering::Release);
    }
    if method == "incremental" {
        if let Some(a) = guard.as_mut().filter(|a| {
            a.roots == m.roots
                && a.protected == m.allow_protected
                && !a.watcher.status().needs_full
                && run.compact.drained.lock().unwrap().as_deref() == Some(&a.scan_id)
        }) {
            a.watcher.acknowledge_through(m.fsevent_id);
            a.scan_id = m.scan_id.clone();
            a.method = method.into();
            a.synced = now_ms();
            notify();
            return;
        }
    }
    *guard = None;
    *LAST.lock().unwrap() = Some(Status {
        scan_id: m.scan_id.clone(),
        roots: m.roots.clone(),
        allow_protected: m.allow_protected,
        last_scan_method: method.into(),
        last_synced_at_ms: m.captured_at_ms,
        auto_synced_generation: GENERATION.load(Ordering::Acquire),
        ..Default::default()
    });
    if m.fsevent_id == 0 || m.volume_uuids.is_empty() {
        return;
    }
    let dir = barrier_dir();
    if let Ok(watcher) =
        fsevents::LiveWatcher::start(&m.roots, m.fsevent_id, dir.as_deref(), Arc::new(notify))
    {
        *guard = Some(Active {
            watcher: Arc::new(watcher),
            roots: m.roots.clone(),
            protected: m.allow_protected,
            scan_id: m.scan_id.clone(),
            method: method.into(),
            synced: m.captured_at_ms,
        });
        notify();
    }
}

pub(in crate::macdisk) fn enable_background_watcher() {
    if !cfg!(target_os = "macos") {
        return;
    }
    THREAD.get_or_init(|| {
        let handle = std::thread::Builder::new()
            .name("mac-disk-auto-sync".into())
            .spawn(background)
            .expect("start disk watcher scheduler");
        handle.thread().clone()
    });
}
const QUIET_MS: u64 = 5_000;
const MAX_DEBOUNCE_MS: u64 = 30_000;
const MIN_INTERVAL: Duration = Duration::from_secs(30);

fn sync_delay(status: &fsevents::WatchStatus, now: u64, throttle: Duration) -> Option<Duration> {
    if status.dirty_count == 0 || status.needs_full {
        return None;
    }
    let quiet = status.last_event_at_ms.saturating_add(QUIET_MS);
    let deadline = status.first_event_at_ms.saturating_add(MAX_DEBOUNCE_MS);
    Some(Duration::from_millis(quiet.min(deadline).saturating_sub(now)).max(throttle))
}

fn background() {
    let mut next = Instant::now();
    loop {
        let ready = ACTIVE.lock().unwrap().as_ref().and_then(|a| {
            let delay = sync_delay(
                &a.watcher.status(),
                now_ms(),
                next.saturating_duration_since(Instant::now()),
            )?;
            Some((a.roots.clone(), a.protected, a.scan_id.clone(), delay))
        });
        let Some((roots, protected, id, delay)) = ready else {
            std::thread::park();
            continue;
        };
        if !delay.is_zero() {
            std::thread::park_timeout(delay);
            continue;
        }
        let path = (roots.len() == 1).then(|| string(&roots[0]));
        // Admission is atomic with user requests under the ordinary registry
        // lock. A scope switch invalidates the captured generation.
        let _ = start_disk_scan_mode_impl(path, true, protected, None, false, Some(&id));
        next = Instant::now() + MIN_INTERVAL;
    }
}
pub(super) fn enabled() -> bool {
    THREAD.get().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_unreconcilable_queue_stays_parked_past_deadline() {
        let mut status = fsevents::WatchStatus::default();
        assert_eq!(sync_delay(&status, 30_000, Duration::ZERO), None);
        status.dirty_count = 1;
        status.needs_full = true;
        assert_eq!(sync_delay(&status, 30_000, Duration::ZERO), None);
    }

    #[test]
    fn sync_waits_for_quiet_or_maximum_age_but_respects_minimum_interval() {
        let mut status = fsevents::WatchStatus {
            dirty_count: 1,
            first_event_at_ms: 1_000,
            last_event_at_ms: 2_000,
            needs_full: false,
        };
        assert_eq!(
            sync_delay(&status, 6_999, Duration::ZERO),
            Some(Duration::from_millis(1))
        );
        assert_eq!(
            sync_delay(&status, 7_000, Duration::ZERO),
            Some(Duration::ZERO)
        );
        status.last_event_at_ms = 30_999;
        assert_eq!(
            sync_delay(&status, 30_999, Duration::ZERO),
            Some(Duration::from_millis(1))
        );
        assert_eq!(
            sync_delay(&status, 31_000, Duration::ZERO),
            Some(Duration::ZERO)
        );
        let throttle = Duration::from_secs(10);
        assert_eq!(sync_delay(&status, 31_000, throttle), Some(throttle));
    }
}
