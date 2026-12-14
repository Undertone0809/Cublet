#![cfg(target_os = "macos")]

//! Black-box FSEvents refresh coverage. These tests launch the actual RPC
//! executable so cache persistence, watcher setup, and worker lifetime match
//! the installed process boundary.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventsGetCurrentEventId() -> u64;
    fn FSEventsCopyUUIDForDevice(dev: libc::dev_t) -> *const std::ffi::c_void;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const std::ffi::c_void);
}

fn fsevents_service_available(root: &Path) -> bool {
    let dev = fs::metadata(root).unwrap().dev() as libc::dev_t;
    // SAFETY: CoreServices returns an owned CFUUIDRef or NULL. Probe the
    // OS independently, so a broken Cublet bridge cannot skip a real test.
    unsafe {
        let uuid = FSEventsCopyUUIDForDevice(dev);
        if uuid.is_null() {
            return false;
        }
        CFRelease(uuid);
        FSEventsGetCurrentEventId() != 0
    }
}

struct TempTree(PathBuf);

impl TempTree {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before unix epoch")
            .as_nanos();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("track-a-integration")
            .join(format!("{}-{nonce}", std::process::id()));
        fs::create_dir_all(&root).expect("create isolated fixture root");
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RpcWorker {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl RpcWorker {
    fn start(home: &Path) -> Self {
        // Release binaries ignore MSM_DISK_CACHE_ROOT. Keep both the normal
        // macOS cache/config locations and the debug override in this fixture.
        let mut child = Command::new(env!("CARGO_BIN_EXE_codex-core"))
            .env("HOME", home)
            .env("MSM_DISK_CACHE_ROOT", home.join("Library/Caches"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start isolated codex-core RPC process");
        let stdin = child.stdin.take().expect("RPC stdin");
        let stdout = child.stdout.take().expect("RPC stdout");
        let mut worker = Self {
            child,
            stdin: BufWriter::new(stdin),
            stdout: BufReader::new(stdout),
            next_id: 1,
        };
        let overview = worker.call("disk_overview", json!({}));
        assert_eq!(
            overview["capacity"]["path"],
            json!(home),
            "refusing to scan outside the isolated test home"
        );
        worker
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        serde_json::to_writer(
            &mut self.stdin,
            &json!({"id": id, "method": method, "params": params}),
        )
        .expect("encode RPC request");
        self.stdin.write_all(b"\n").expect("write RPC request");
        self.stdin.flush().expect("flush RPC request");

        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read RPC response");
        assert!(!line.is_empty(), "RPC process closed stdout unexpectedly");
        let response: Value = serde_json::from_str(&line).expect("decode RPC response");
        assert_eq!(response.get("id"), Some(&json!(id)), "RPC id mismatch");
        assert_eq!(
            response.get("ok"),
            Some(&json!(true)),
            "RPC failed: {response}"
        );
        response.get("result").expect("RPC result field").clone()
    }

    fn status(&mut self) -> Value {
        self.call("get_disk_watch_status", json!({}))
    }

    fn scan(&mut self, root: &Path, mode: &str) -> Value {
        let started = self.call(
            "start_disk_scan",
            json!({
                "path": root,
                "refresh": true,
                "allowProtected": false,
                "mode": mode,
            }),
        );
        let scan_id = started
            .get("scanId")
            .and_then(Value::as_str)
            .expect("scanId in start response")
            .to_owned();
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let snapshot = self.call("get_disk_scan", json!({"scanId": scan_id}));
            match snapshot.get("status").and_then(Value::as_str) {
                Some("complete") => return snapshot,
                Some("running") => {}
                status => panic!("scan did not complete: {status:?}; snapshot={snapshot}"),
            }
            assert!(Instant::now() < deadline, "scan timed out: {scan_id}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn view(&mut self, scan: &Value, path: &Path) -> Value {
        self.call(
            "get_disk_scan_view",
            json!({
                "scanId": scan["scanId"],
                "path": path,
            }),
        )
    }

    fn cached(&mut self, root: &Path) -> Value {
        self.call(
            "get_cached_disk_scan",
            json!({"path": root, "allowProtected": false}),
        )
    }
}

impl Drop for RpcWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn canonical_snapshot(mut snapshot: Value) -> Value {
    if let Some(object) = snapshot.as_object_mut() {
        for key in [
            "scanId",
            "startedAtMs",
            "updatedAtMs",
            "elapsedMs",
            "currentPath",
            "cacheHit",
            "cacheAgeMs",
            "scanMethod",
            "sourceScanId",
            "fallbackReason",
        ] {
            object.remove(key);
        }
        for key in ["entries", "treemapEntries", "applications", "issues"] {
            if let Some(rows) = object.get_mut(key).and_then(Value::as_array_mut) {
                rows.sort_by(|a, b| {
                    let path_a = a.get("path").and_then(Value::as_str).unwrap_or("");
                    let path_b = b.get("path").and_then(Value::as_str).unwrap_or("");
                    let kind_a = a.get("kind").and_then(Value::as_str).unwrap_or("");
                    let kind_b = b.get("kind").and_then(Value::as_str).unwrap_or("");
                    (path_a, kind_a).cmp(&(path_b, kind_b))
                });
            }
        }
    }
    snapshot
}

fn assert_scan_parity(auto: &Value, full: &Value, label: &str) {
    assert_eq!(auto["status"], "complete", "auto {label}");
    assert_eq!(full["status"], "complete", "full {label}");
    assert_eq!(
        full["scanMethod"], "full",
        "full mode did not report full for {label}: {full}"
    );
    assert_eq!(
        canonical_snapshot(auto.clone()),
        canonical_snapshot(full.clone()),
        "incremental result differs from full oracle for {label}"
    );
}

fn check_parity(worker: &mut RpcWorker, fixture: &Path, label: &str) -> (Value, Value) {
    let auto = worker.scan(fixture, "auto");
    let full = worker.scan(fixture, "full");
    assert_scan_parity(&auto, &full, label);
    assert_eq!(
        auto["scanMethod"], "incremental",
        "auto mode was not incremental for {label}: {auto}"
    );
    let status = worker.status();
    assert_eq!(
        status["watching"], true,
        "watcher stopped after {label}: {status}"
    );
    assert!(
        status["autoSyncedGeneration"].is_number(),
        "missing watch generation: {status}"
    );
    (auto, full)
}

fn write_seed(path: &Path, bytes: usize) {
    fs::write(path, vec![b'x'; bytes]).expect("write fixture file");
}

#[test]
fn real_fsevents_refresh_matches_full_oracle_across_mutations_and_restart() {
    let temporary = TempTree::new();
    let fixture = temporary.path().join("fixture");
    let nested = fixture.join("deep/branch/deeper");
    fs::create_dir_all(&nested).expect("create nested fixture");
    let existing = fixture.join("existing.bin");
    let owner = fixture.join("hardlink-owner.bin");
    write_seed(&existing, 128 * 1024);
    write_seed(&owner, 96 * 1024);
    write_seed(&nested.join("leaf.bin"), 32 * 1024);

    let mut worker = RpcWorker::start(temporary.path());
    let baseline = worker.scan(&fixture, "full");
    assert_eq!(baseline["scanMethod"], "full");
    let status = worker.status();
    assert_eq!(status["scanId"], baseline["scanId"]);
    assert_eq!(status["roots"], baseline["roots"]);
    assert_eq!(status["allowProtected"], false);
    assert!(
        status["autoSyncedGeneration"].is_number(),
        "watch status omitted autoSyncedGeneration: {status}"
    );

    // In restricted CI/sandboxed sessions the OS service can deny the native
    // event stream. Only the direct API probe may select the fallback branch;
    // a broken watcher with an available service must fail the integration.
    let events_available = fsevents_service_available(&fixture);
    if !events_available {
        assert_eq!(
            status["watching"], false,
            "watcher claimed service availability despite a zero FSEvents probe: {status}"
        );
        fs::write(fixture.join("fallback-probe.bin"), vec![b'f'; 8192]).unwrap();
        let auto = worker.scan(&fixture, "auto");
        let full = worker.scan(&fixture, "full");
        assert_scan_parity(&auto, &full, "FSEvents-unavailable fallback");
        assert_eq!(
            auto["scanMethod"], "full",
            "unavailable FSEvents must fall back to a full scan: {auto}"
        );
        assert!(
            auto["fallbackReason"]
                .as_str()
                .is_some_and(|reason| reason.contains("FSEvents")),
            "fallback did not name the unavailable FSEvents service: {auto}"
        );
        eprintln!("SKIP real FSEvents mutation coverage: event-id or volume-UUID probe unavailable; full-scan fallback parity passed.");
        return;
    }
    assert_eq!(
        status["watching"], true,
        "FSEvents service is available but watcher did not start: {status}"
    );

    let generation_before = status["autoSyncedGeneration"]
        .as_u64()
        .expect("autoSyncedGeneration is an unsigned integer");
    fs::write(
        fixture.join("background-created.bin"),
        vec![b'b'; 24 * 1024],
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let synced_status = loop {
        let current = worker.status();
        assert_eq!(
            current["watching"], true,
            "watcher failed during background sync: {current}"
        );
        let generation = current["autoSyncedGeneration"]
            .as_u64()
            .expect("autoSyncedGeneration is an unsigned integer");
        if generation > generation_before {
            break current;
        }
        assert!(
            Instant::now() < deadline,
            "background watcher did not advance generation: {current}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        synced_status["lastScanMethod"], "incremental",
        "background sync did not report incremental: {synced_status}"
    );
    let background_snapshot = worker.cached(&fixture);
    assert_eq!(synced_status["scanId"], background_snapshot["scanId"]);
    assert_eq!(synced_status["allowProtected"], false);
    assert!(
        background_snapshot.is_object(),
        "background sync was not visible from get_cached_disk_scan: {background_snapshot}"
    );
    assert_eq!(
        background_snapshot["scanMethod"], "incremental",
        "cached background result lost its scan method: {background_snapshot}"
    );
    let background_oracle = worker.scan(&fixture, "full");
    assert_scan_parity(
        &background_snapshot,
        &background_oracle,
        "background auto-sync cached result",
    );

    fs::write(fixture.join("created.bin"), vec![b'c'; 24 * 1024]).unwrap();
    check_parity(&mut worker, &fixture, "file create");

    fs::OpenOptions::new()
        .append(true)
        .open(&existing)
        .unwrap()
        .write_all(&vec![b'a'; 48 * 1024])
        .unwrap();
    check_parity(&mut worker, &fixture, "in-place append");

    fs::OpenOptions::new()
        .write(true)
        .open(&existing)
        .unwrap()
        .set_len(4096)
        .unwrap();
    check_parity(&mut worker, &fixture, "in-place truncate");

    fs::remove_file(fixture.join("created.bin")).unwrap();
    check_parity(&mut worker, &fixture, "file delete");

    let old_subtree = fixture.join("new-subtree");
    fs::create_dir_all(old_subtree.join("child")).unwrap();
    write_seed(&old_subtree.join("child/value.bin"), 40 * 1024);
    check_parity(&mut worker, &fixture, "subtree create");

    let moved_subtree = fixture.join("renamed-subtree");
    fs::rename(&old_subtree, &moved_subtree).unwrap();
    check_parity(&mut worker, &fixture, "subtree rename");

    fs::remove_dir_all(&moved_subtree).unwrap();
    check_parity(&mut worker, &fixture, "subtree delete");

    let replacement = fixture.join("replacement.tmp");
    write_seed(&replacement, 80 * 1024);
    fs::rename(&replacement, &existing).unwrap();
    check_parity(&mut worker, &fixture, "same-path inode swap");

    let alias = fixture.join("hardlink-alias.bin");
    fs::hard_link(&owner, &alias).expect("create hard link");
    check_parity(&mut worker, &fixture, "hardlink alias create");

    fs::remove_file(&owner).unwrap();
    check_parity(&mut worker, &fixture, "hardlink owner unlink");

    let deep = fixture.join("deep/branch");
    let auto = worker.scan(&fixture, "auto");
    assert_eq!(
        auto["scanMethod"], "incremental",
        "deep directory view source did not stay incremental: {auto}"
    );
    let auto_view = worker.view(&auto, &deep);
    let full = worker.scan(&fixture, "full");
    assert_scan_parity(&auto, &full, "deep directory view source");
    let full_view = worker.view(&full, &deep);
    assert_eq!(
        canonical_snapshot(auto_view),
        canonical_snapshot(full_view),
        "incremental deep view differs from full oracle"
    );

    // Restarting the RPC process proves that the next refresh uses the durable
    // inventory and starts a fresh filesystem watcher for this scope.
    drop(worker);
    let after_restart = fixture.join("after-restart.bin");
    write_seed(&after_restart, 56 * 1024);
    let mut restarted = RpcWorker::start(temporary.path());
    let auto = restarted.scan(&fixture, "auto");
    assert_eq!(
        auto["scanMethod"], "incremental",
        "restart did not refresh from the durable tree: {auto}"
    );
    let auto_view = restarted.view(&auto, &deep);
    let full = restarted.scan(&fixture, "full");
    assert_scan_parity(&auto, &full, "post-restart create");
    let full_view = restarted.view(&full, &deep);
    assert_eq!(
        canonical_snapshot(auto_view),
        canonical_snapshot(full_view),
        "post-restart deep view differs from full oracle"
    );
    let status = restarted.status();
    assert_eq!(
        status["watching"], true,
        "watcher not restored after restart: {status}"
    );
    assert!(
        status["autoSyncedGeneration"].is_number(),
        "missing post-restart generation: {status}"
    );
}
