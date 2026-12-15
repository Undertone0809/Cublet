use super::*;

pub(super) const FLUSH_INTERVAL: Duration = Duration::from_secs(300);
static PERSISTENCE: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

// A coordinator can be replacing the slot or joining a previous writer.
// Report busy immediately instead of blocking a worker-status request.
pub(in crate::macdisk) fn persistence_busy() -> bool {
    writer_busy(&PERSISTENCE)
}

fn writer_busy(writer: &Mutex<Option<std::thread::JoinHandle<()>>>) -> bool {
    writer.try_lock().map_or(true, |slot| {
        slot.as_ref().is_some_and(|task| !task.is_finished())
    })
}

// Never wait while holding registry or cache storage. The writer takes only
// storage, and the audit lease survives the coordinator returning to RPC.
pub(in crate::macdisk) fn join_persistence() {
    let mut slot = PERSISTENCE.lock().unwrap();
    if let Some(task) = slot.take() {
        let _ = task.join();
    }
}

impl State {
    pub(in crate::macdisk) fn has_tree(&self) -> bool {
        self.tree.lock().unwrap().is_some()
    }

    pub(super) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.tree.lock().unwrap().take();
    }

    pub(in crate::macdisk) fn background_flush_due(&self) -> bool {
        self.background.is_some()
            && self
                .last_flush
                .lock()
                .unwrap()
                .is_some_and(|last| last.elapsed() >= FLUSH_INTERVAL)
    }

    pub(in crate::macdisk) fn defer_tree(&self, method: &str) -> bool {
        method == "incremental" && self.has_tree()
    }
}

pub(in crate::macdisk) fn queue_tree(run: &Arc<Run>, key: &str, scan_id: &str) {
    let mut slot = PERSISTENCE.lock().unwrap();
    if let Some(prior) = slot.take() {
        let _ = prior.join();
    }
    let lease = cache_audit_lease().ok().flatten();
    let Some(path) = cache_file(key) else { return };
    let id = scan_id.to_owned();
    let run = run.clone();
    let persist = move || {
        let _lease = lease;
        let start = Instant::now();
        if let Ok(_storage) = cache_storage_lock().lock() {
            // A focused scan or another process may have replaced the endpoint.
            #[derive(Deserialize)]
            struct Endpoint {
                snapshot: Identity,
            }
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Identity {
                scan_id: String,
            }
            if cache_codec::read_header::<Endpoint>(&path)
                .is_some_and(|(_, current)| current.snapshot.scan_id == id)
            {
                run.compact.persist(
                    &path,
                    configured_cache_limit() * MIB - CATALOG_RESERVE_BYTES,
                );
            }
        }
        run.compact.trace.add("cubt_persist_ms", start.elapsed());
        run.compact.trace.finish();
    };
    *slot = Some(std::thread::spawn(persist));
}

// Runs retain their generation-specific directory rows for navigation. Only
// the current generation needs the much larger directory arena.
pub(in crate::macdisk) fn retire_predecessors(reg: &Registry, run: &Run, snapshot: &DiskScan) {
    for (id, old) in &reg.runs {
        if id != &snapshot.scan_id
            && old.allow_protected == run.allow_protected
            && old.finalized.load(Ordering::Acquire)
            && old.snapshot.lock().is_ok_and(|s| s.roots == snapshot.roots)
        {
            old.compact.memory_only.store(false, Ordering::Release);
            old.compact.retire();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiescence_includes_queued_running_and_joining_persistence() {
        let writer = Mutex::new(None);
        assert!(!writer_busy(&writer));
        let (release, wait) = std::sync::mpsc::channel();
        {
            let mut slot = writer.lock().unwrap();
            assert!(writer_busy(&writer), "enqueue is in progress");
            *slot = Some(std::thread::spawn(move || wait.recv().unwrap()));
        }
        assert!(writer_busy(&writer));
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while writer_busy(&writer) {
            assert!(
                Instant::now() < deadline,
                "finished handles must not prevent reload"
            );
            std::thread::yield_now();
        }
        let mut slot = writer.lock().unwrap();
        let task = slot.take().unwrap();
        assert!(writer_busy(&writer), "join in progress");
        task.join().unwrap();
        drop(slot);
        assert!(!writer_busy(&writer));
    }
}
