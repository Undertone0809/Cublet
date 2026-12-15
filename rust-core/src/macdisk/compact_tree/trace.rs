use super::*;

// Keep clocks monotonic, including the asynchronous companion write. No paths
// or inventory contents are included in diagnostics.
#[derive(Default)]
pub(in crate::macdisk) struct Trace {
    start: OnceLock<Instant>,
    values: Mutex<BTreeMap<&'static str, f64>>,
}
impl Trace {
    pub(super) fn start(&self) {
        if std::env::var_os("CUBLET_PERF_TRACE").as_deref() == Some(OsStr::new("1")) {
            let _ = self.start.set(Instant::now());
        }
    }

    pub(in crate::macdisk) fn add(&self, key: &'static str, duration: Duration) {
        if self.start.get().is_some() {
            *self.values.lock().unwrap().entry(key).or_default() += duration.as_secs_f64() * 1000.0;
        }
    }

    pub(super) fn count(&self, key: &'static str, value: usize) {
        if cfg!(test) || self.start.get().is_some() {
            self.values.lock().unwrap().insert(key, value as f64);
        }
    }

    #[cfg(test)]
    pub(super) fn test_count(&self, key: &str) -> usize {
        self.values
            .lock()
            .unwrap()
            .get(key)
            .copied()
            .unwrap_or_default() as usize
    }

    pub(in crate::macdisk) fn ready(&self) {
        let Some(start) = self.start.get() else {
            return;
        };
        let mut values = self.values.lock().unwrap();
        // A synchronous cursor update runs inside write_cache. Avoid
        // double-counting it, while keeping deferred compression separate.
        let sync = values.get("cubt_persist_ms").copied().unwrap_or_default();
        if let Some(write) = values.get_mut("write_cache_ms") {
            *write -= sync;
        }
        values.insert("ready_ms", start.elapsed().as_secs_f64() * 1000.0);
    }

    pub(in crate::macdisk) fn finish(&self) {
        let Some(start) = self.start.get() else {
            return;
        };
        let values = self.values.lock().unwrap();
        let v = |key| values.get(key).copied().unwrap_or_default();
        eprintln!(
            "CUBLET_PERF fsevents_ms={:.3} load_ms={:.3} hardlink_ms={:.3} aliases={} external_inodes={} dirty_dirs={} dense_dirs={} dense_files={} scan_ms={:.3} rollup_ms={:.3} snapshot_ms={:.3} write_cache_ms={:.3} cubt_persist_ms={:.3} ready_ms={:.3} total_ms={:.3}",
            v("fsevents_ms"), v("load_ms"), v("hardlink_ms"), v("aliases"), v("external_inodes"), v("dirty_dirs"), v("dense_dirs"), v("dense_files"),
            v("scan_ms"), v("rollup_ms"), v("snapshot_ms"), v("write_cache_ms"), v("cubt_persist_ms"), v("ready_ms"), start.elapsed().as_secs_f64()*1000.0
        );
    }
}
