//! Cursor reservations are acquired before a scan opens any directory. Only
//! optional stealing consumes dynamic slots, and it never waits for one.
use super::MAX_DIRECTORY_HANDLES;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

const ROOT_SLOTS: usize = 2;
const MAX_SPLIT_ANCHORS: usize = 48;
const PROCESS_DIRECTORY_SLOTS: usize = 640;
const PREFERRED_HEADROOM: usize = 32;
const MIN_HEADROOM: usize = 8;

#[derive(Default)]
struct ProcessPool {
    reserved: Mutex<usize>,
    released: Condvar,
}

impl ProcessPool {
    fn reserve(
        self: &Arc<Self>,
        roots: usize,
        requested_workers: usize,
        soft_limit: usize,
        cancelled: &AtomicBool,
    ) -> Result<Option<Arc<ScanBudget>>, String> {
        if cancelled.load(Relaxed) {
            return Ok(None);
        }
        let minimum = ROOT_SLOTS + MAX_DIRECTORY_HANDLES;
        // Prefer headroom for non-traversal FDs (standard streams, SQLite,
        // caches and live listing). On a low limit still admit one full DFS
        // whenever the minimum headroom fits. Never shrink the depth limit.
        let headroom = soft_limit
            .saturating_sub(minimum)
            .clamp(MIN_HEADROOM, PREFERRED_HEADROOM);
        let total = soft_limit
            .saturating_sub(headroom)
            .min(PROCESS_DIRECTORY_SLOTS);
        if total < minimum {
            return Err(format!(
                "Open-file limit {soft_limit} is too low for disk traversal (needs {minimum} directory slots plus {MIN_HEADROOM} other descriptors)"
            ));
        }
        let mut reserved = self.reserved.lock().unwrap_or_else(|err| err.into_inner());
        loop {
            if cancelled.load(Relaxed) {
                return Ok(None);
            }
            let free = total.saturating_sub(*reserved);
            if free >= minimum {
                let workers = requested_workers
                    .max(1)
                    .min((free - ROOT_SLOTS) / MAX_DIRECTORY_HANDLES);
                let cursor_slots = workers * MAX_DIRECTORY_HANDLES;
                let root_batch = roots.max(1).min((free - cursor_slots) / ROOT_SLOTS);
                let required = root_batch * ROOT_SLOTS + cursor_slots;
                let split_slots = if workers > 1 {
                    (free - required).min(MAX_SPLIT_ANCHORS)
                } else {
                    0
                };
                let slots = required + split_slots;
                *reserved += slots;
                return Ok(Some(Arc::new(ScanBudget::new(
                    workers,
                    root_batch,
                    slots,
                    split_slots,
                    Some(ProcessLease {
                        pool: self.clone(),
                        slots,
                    }),
                ))));
            }
            // A concurrent scan may own the room for even one worst-case
            // stack. Wait here, with no traversal FD or queue lock held.
            (reserved, _) = self
                .released
                .wait_timeout(reserved, Duration::from_millis(50))
                .unwrap_or_else(|err| err.into_inner());
        }
    }
}

struct ProcessLease {
    pool: Arc<ProcessPool>,
    slots: usize,
}

impl Drop for ProcessLease {
    fn drop(&mut self) {
        let mut reserved = self
            .pool
            .reserved
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *reserved -= self.slots;
        self.pool.released.notify_all();
    }
}

pub(super) struct ScanBudget {
    workers: usize,
    root_batch: usize,
    split_slots: usize,
    split_in_use: AtomicUsize,
    _lease: Option<ProcessLease>,
    #[cfg(test)]
    limit: usize,
    #[cfg(test)]
    in_use: AtomicUsize,
    #[cfg(test)]
    peak: AtomicUsize,
    #[cfg(test)]
    denied_splits: AtomicUsize,
}

impl ScanBudget {
    fn new(
        workers: usize,
        root_batch: usize,
        _limit: usize,
        split_slots: usize,
        lease: Option<ProcessLease>,
    ) -> Self {
        Self {
            workers,
            root_batch,
            split_slots,
            split_in_use: AtomicUsize::new(0),
            _lease: lease,
            #[cfg(test)]
            limit: _limit,
            #[cfg(test)]
            in_use: AtomicUsize::new(0),
            #[cfg(test)]
            peak: AtomicUsize::new(0),
            #[cfg(test)]
            denied_splits: AtomicUsize::new(0),
        }
    }

    pub(super) fn acquire(
        roots: usize,
        requested_workers: usize,
        cancelled: &AtomicBool,
    ) -> Result<Option<Arc<Self>>, String> {
        static POOL: OnceLock<Arc<ProcessPool>> = OnceLock::new();
        POOL.get_or_init(Arc::default)
            .reserve(roots, requested_workers, soft_limit(), cancelled)
    }

    pub(super) fn workers(&self) -> usize {
        self.workers
    }

    pub(super) fn root_batch(&self) -> usize {
        self.root_batch
    }

    // Each worker can reach at most MAX_DIRECTORY_HANDLES simultaneously.
    // Each producer owns one cursor or transient root-parent metadata FD,
    // plus one root anchor that queued jobs may retain after producer EOF.
    pub(super) fn reserved_slot(self: &Arc<Self>) -> OpenSlot {
        OpenSlot::new(self, false)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn try_split_slot(self: &Arc<Self>) -> Option<OpenSlot> {
        if self
            .split_in_use
            .fetch_update(Relaxed, Relaxed, |count| {
                (count < self.split_slots).then_some(count + 1)
            })
            .is_err()
        {
            #[cfg(test)]
            self.denied_splits.fetch_add(1, Relaxed);
            return None;
        }
        Some(OpenSlot::new(self, true))
    }

    #[cfg(test)]
    pub(super) fn fixture(roots: usize, workers: usize, split_slots: usize) -> Arc<Self> {
        Arc::new(Self::new(
            workers,
            roots,
            roots * ROOT_SLOTS + workers * MAX_DIRECTORY_HANDLES + split_slots,
            split_slots,
            None,
        ))
    }

    #[cfg(test)]
    pub(super) fn usage(&self) -> (usize, usize, usize, usize) {
        (
            self.in_use.load(Relaxed),
            self.peak.load(Relaxed),
            self.limit,
            self.denied_splits.load(Relaxed),
        )
    }
}

// Owners declare the actual FD/reader before this slot: Rust drops fields
// in declaration order, so a slot cannot be reused before close(2).
pub(super) struct OpenSlot {
    budget: Arc<ScanBudget>,
    split: bool,
}

impl OpenSlot {
    fn new(budget: &Arc<ScanBudget>, split: bool) -> Self {
        #[cfg(test)]
        {
            let in_use = budget.in_use.fetch_add(1, Relaxed) + 1;
            budget.peak.fetch_max(in_use, Relaxed);
            assert!(in_use <= budget.limit, "scan FD reservation exceeded");
        }
        Self {
            budget: budget.clone(),
            split,
        }
    }

    pub(super) fn budget(&self) -> &Arc<ScanBudget> {
        &self.budget
    }
}

impl Drop for OpenSlot {
    fn drop(&mut self) {
        #[cfg(test)]
        self.budget.in_use.fetch_sub(1, Relaxed);
        if self.split {
            self.budget.split_in_use.fetch_sub(1, Relaxed);
        }
    }
}

fn soft_limit() -> usize {
    #[cfg(unix)]
    {
        let mut limits = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limits.as_mut_ptr()) } == 0 {
            return usize::try_from(unsafe { limits.assume_init() }.rlim_cur).unwrap_or(usize::MAX);
        }
    }
    // getrlimit is not supported on every target. Use a conservative fallback.
    256
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_reservations_preserve_depth_and_headroom_across_scans() {
        let pool = Arc::new(ProcessPool::default());
        let cancel = AtomicBool::new(false);
        let broad = pool.reserve(8, 4, 1024, &cancel).unwrap().unwrap();
        let focused = pool.reserve(1, 2, 1024, &cancel).unwrap().unwrap();
        assert_eq!((broad.workers(), broad.usage().2), (4, 320));
        assert_eq!((focused.workers(), focused.usage().2), (2, 178));
        drop((broad, focused));

        let broad = pool.reserve(1, 2, 280, &cancel).unwrap().unwrap();
        let focused = pool.reserve(1, 2, 280, &cancel).unwrap().unwrap();
        assert_eq!((broad.workers(), focused.workers()), (2, 1));
        assert!(broad.usage().2 + focused.usage().2 <= 280 - PREFERRED_HEADROOM);
        drop((broad, focused));

        let benchmark = pool.reserve(8, 8, 1024, &cancel).unwrap().unwrap();
        assert_eq!((benchmark.workers(), benchmark.usage().2), (8, 576));
    }

    #[test]
    fn exhausted_process_pool_waits_before_open_and_honors_cancel() {
        let pool = Arc::new(ProcessPool::default());
        let cancel = AtomicBool::new(false);
        let room_for_one = MAX_DIRECTORY_HANDLES + ROOT_SLOTS + MIN_HEADROOM;
        assert!(pool.reserve(1, 4, room_for_one - 1, &cancel).is_err());
        let active = pool.reserve(8, 4, room_for_one, &cancel).unwrap().unwrap();
        assert_eq!(active.workers(), 1);
        assert_eq!(active.root_batch(), 1);
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let pool = &pool;
            let cancel = &cancel;
            scope.spawn(move || {
                let reservation = pool.reserve(1, 2, room_for_one, cancel).unwrap();
                send.send(reservation.is_none()).unwrap();
            });
            let while_active = receive.recv_timeout(Duration::from_millis(100));
            cancel.store(true, Relaxed);
            assert_eq!(
                while_active,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            );
            assert_eq!(receive.recv_timeout(Duration::from_secs(2)), Ok(true));
        });
        drop(active);
        let uncancelled = AtomicBool::new(false);
        assert!(pool
            .reserve(1, 4, room_for_one, &uncancelled)
            .unwrap()
            .is_some());
    }
}
