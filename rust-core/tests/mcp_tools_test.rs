use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TIMEOUT: Duration = Duration::from_secs(10);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);
        let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "cublet-mcp-stdio-{}-{timestamp}-{sequence}",
                std::process::id()
            ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Rpc {
    process: Child,
    input: Option<ChildStdin>,
    output: Receiver<String>,
    reader: Option<JoinHandle<()>>,
    id: u64,
    compact: bool,
}

impl Rpc {
    fn start(root: &Path, flags: &[&str]) -> Self {
        let home = root.join("home");
        let temp = root.join("tmp");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir(&temp).unwrap();
        let mut process = Command::new(env!("CARGO_BIN_EXE_codex-core"))
            .arg("--mcp")
            .args(flags)
            .env("HOME", &home)
            .env("TMPDIR", &temp)
            .env("MSM_DISK_CACHE_ROOT", root.join("cache"))
            .env("XDG_CACHE_HOME", root.join("xdg-cache"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = process.stdin.take().unwrap();
        let stdout = process.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut rpc = Self {
            process,
            input: Some(input),
            output,
            reader: Some(reader),
            id: 0,
            compact: flags.contains(&"--profile"),
        };
        let initialized = rpc.request(
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"mcp-tools-test","version":"1"}}),
        );
        assert_eq!(initialized["protocolVersion"], "2025-11-25");
        assert_eq!(initialized["serverInfo"]["name"], "cublet-cleaner");
        rpc.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        rpc
    }

    fn send(&mut self, frame: Value) {
        writeln!(self.input.as_mut().unwrap(), "{frame}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}));
        let line = self
            .output
            .recv_timeout(TIMEOUT)
            .unwrap_or_else(|error| panic!("{method}: {error}"));
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], self.id);
        assert!(response["result"].is_object(), "{method}: {response}");
        response["result"].clone()
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let result = self.request("tools/call", json!({"name":name,"arguments":arguments}));
        assert_eq!(result["isError"], false, "{name}: {result}");
        let text_value: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        if self.compact {
            assert!(result.get("structuredContent").is_none(), "{name}");
        } else {
            assert_eq!(result["structuredContent"], text_value, "{name}");
        }
        text_value
    }

    fn call_error(&mut self, name: &str, arguments: Value, expected: &str) {
        let result = self.request("tools/call", json!({"name":name,"arguments":arguments}));
        assert_eq!(result["isError"], true, "{name}: {result}");
        assert_eq!(result["content"][0]["text"], expected, "{name}");
    }

    fn finish(mut self) {
        self.input.take();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "codex-core did not exit after EOF"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        self.input.take();
        let _ = self.process.kill();
        let _ = self.process.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[test]
fn tools_list_checks_all_four_stdio_modes() {
    let fixture = Fixture::new();
    let mut unique = HashSet::new();
    for (index, (flags, cleanup_profile, enabled)) in [
        (&[][..], false, false),
        (&["--allow-cleanup"][..], false, true),
        (&["--profile", "cleanup"][..], true, false),
        (&["--profile", "cleanup", "--allow-cleanup"][..], true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let root = fixture.0.join(index.to_string());
        let mut rpc = Rpc::start(&root, flags);
        let result = rpc.request("tools/list", json!({}));
        let listed = result["tools"].as_array().unwrap();
        let mut expected = if cleanup_profile {
            HashMap::from([("cleanup_status", [false, false, false, false])])
        } else {
            HashMap::from([
                ("storage_status", [true, false, true, false]),
                ("scan", [false, false, false, false]),
                ("scan_poll", [true, false, true, false]),
                ("scan_view", [true, false, true, false]),
                ("scan_list", [true, false, true, false]),
                ("scan_growth", [true, false, true, false]),
                ("scan_history", [true, false, true, false]),
                ("scan_cancel", [false, false, true, false]),
                ("cleanup_preview", [false, false, false, false]),
                ("cleanup_status", [false, false, false, false]),
                ("cleanup_cancel", [false, false, true, false]),
            ])
        };
        if cleanup_profile {
            if enabled {
                expected.insert("reclaim_space", [false, true, false, false]);
            }
            assert!(serde_json::to_vec(&result["tools"]).unwrap().len() < 12 * 1024);
        } else {
            if enabled {
                expected.insert("cleanup_execute", [false, true, true, false]);
            }
            if cfg!(target_os = "macos") {
                expected.extend([
                    ("search_applications", [true, false, true, false]),
                    ("get_cleanup_disposition", [true, false, true, false]),
                    ("preview_app_uninstall", [false, false, false, false]),
                ]);
                if enabled {
                    expected.insert("execute_app_uninstall", [false, true, true, false]);
                }
            }
        }
        for definition in listed {
            let name = definition["name"].as_str().unwrap();
            unique.insert(name.to_owned());
            let values = expected
                .remove(name)
                .unwrap_or_else(|| panic!("{flags:?}: unexpected or duplicate {name}"));
            let annotations = definition["annotations"].as_object().unwrap();
            assert_eq!(annotations.len(), 4, "{flags:?} {name}: {annotations:?}");
            for (key, value) in [
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ]
            .into_iter()
            .zip(values)
            {
                assert!(annotations[key].is_boolean(), "{flags:?} {name}.{key}");
                assert_eq!(annotations[key], value, "{flags:?} {name}.{key}");
            }
        }
        assert!(expected.is_empty(), "{flags:?}: missing {expected:?}");
        if cleanup_profile {
            rpc.call_error(
                "cleanup_status",
                json!({"operationId":"missing","waitMs":0,"cancel":true}),
                "Unknown or expired cleanup job",
            );
            rpc.call_error(
                "cleanup_status",
                json!({"operationId":"missing","waitMs":2001}),
                "Invalid argument waitMs (expected integer 0..=2000)",
            );
            if enabled {
                rpc.call_error(
                    "reclaim_space",
                    json!({"scope":"/unused","targetAvailableBytes":0}),
                    "Invalid argument targetAvailableBytes (expected integer >= 1)",
                );
                let scope = root.join("empty");
                fs::create_dir(&scope).unwrap();
                let goal = json!({"scope":scope,"targetAvailableBytes":1,"waitMs":0});
                let first = reclaim_noop(&mut rpc, goal.clone());
                let replay = reclaim_noop(&mut rpc, goal);
                assert_ne!(first, replay);
                assert!(fs::read_dir(scope).unwrap().next().is_none());
            } else {
                rpc.call_error("reclaim_space", json!({}), "Unknown or disabled tool");
            }
        }
        rpc.finish();
    }
    assert_eq!(
        unique.len(),
        if cfg!(target_os = "macos") { 17 } else { 13 }
    );
}

fn reclaim_noop(rpc: &mut Rpc, goal: Value) -> Value {
    let started = rpc.call("reclaim_space", goal);
    let operation = &started["operationId"];
    assert!(operation.is_string(), "{started}");
    let finished = poll(
        || {
            rpc.call(
                "cleanup_status",
                json!({"operationId":operation,"waitMs":0}),
            )
        },
        "state",
        &["running", "measuring"],
    );
    assert_eq!(finished["state"], "completed", "{finished}");
    assert_eq!(finished["deletedFiles"], 0);
    assert_eq!(finished["goalReached"], true);
    let cancelled = rpc.call(
        "cleanup_status",
        json!({"operationId":operation,"cancel":true,"waitMs":0}),
    );
    assert_eq!(cancelled["state"], "completed");
    assert_eq!(cancelled["operationId"], *operation);
    operation.clone()
}

fn poll(mut read: impl FnMut() -> Value, key: &str, active: &[&str]) -> Value {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let state = read();
        if !active.contains(&state[key].as_str().unwrap()) {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "background work did not finish: {state}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn scan_result(rpc: &mut Rpc, job: &Value) -> Value {
    poll(
        || rpc.call("scan_poll", json!({"jobId":job,"limit":2})),
        "status",
        &["loadingCache", "starting", "running", "cancelling"],
    )
}

#[test]
fn safe_stdio_calls_use_scoped_scan_and_cleanup_fixtures() {
    let fixture = Fixture::new();
    let mut rpc = Rpc::start(&fixture.0, &["--allow-cleanup"]);
    let home = fixture.0.join("home");
    let project = home.join("project");
    let target = project.join("target");
    let artifact = target.join("debug/deps/fixture.rlib");
    fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.0.0'\n",
    )
    .unwrap();
    fs::write(&artifact, b"initial").unwrap();

    let storage = rpc.call("storage_status", json!({}));
    assert_eq!(storage["overview"]["capacity"]["path"], json!(home));
    assert!(
        storage["overview"]["capacity"]["totalBytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(storage["cacheMode"], "isolated");
    assert_eq!(storage["cleanupEnabled"], true);
    let scan_args = json!({"path":target,"allowProtected":true});
    let first = rpc.call("scan", scan_args.clone())["jobId"].clone();
    let complete = scan_result(&mut rpc, &first);
    assert_eq!(complete["status"], "complete", "{complete}");
    assert_eq!(complete["current"]["roots"], json!([target]));
    let view_args = json!({"jobId":first,"path":target,"source":"current","limit":1});
    let view = rpc.call("scan_view", view_args.clone());
    assert_eq!(view["viewPath"], json!(target));
    assert_eq!(view["scanId"], complete["current"]["scanId"]);
    assert_eq!(view["entries"].as_array().unwrap().len(), 1);
    let list = rpc.call("scan_list", view_args);
    assert_eq!(list["entries"][0]["path"], json!(target.join("debug")));
    assert_eq!(list["hasMore"], false);
    let before = rpc.call("scan_history", json!({"jobId":first}));
    let baseline = &before["current"]["id"];
    assert!(baseline.is_string(), "{before}");
    assert_eq!(before["snapshots"], json!([]));

    let contents = vec![b'x'; 128 * 1024];
    fs::write(&artifact, &contents).unwrap();
    let second = rpc.call("scan", scan_args.clone())["jobId"].clone();
    assert_ne!(first, second);
    let complete = scan_result(&mut rpc, &second);
    assert_eq!(complete["status"], "complete", "{complete}");
    let history = rpc.call("scan_history", json!({"jobId":second,"limit":1}));
    assert_eq!(&history["snapshots"][0]["id"], baseline);
    assert_ne!(history["current"]["id"], *baseline);
    let growth = rpc.call(
        "scan_growth",
        json!({"jobId":second,"path":target,"baselineId":baseline,"limit":2}),
    );
    assert_eq!(growth["status"], "ready", "{growth}");
    assert_eq!(growth["baselineId"], *baseline);
    assert_eq!(growth["currentId"], history["current"]["id"]);

    let third = rpc.call("scan", scan_args)["jobId"].clone();
    let cancelled = rpc.call("scan_cancel", json!({"jobId":third}));
    assert_eq!(cancelled["jobId"], third);
    let final_scan = scan_result(&mut rpc, &third);
    if cancelled["cancelRequested"] == true {
        assert_eq!(final_scan["status"], "cancelled", "{final_scan}");
    } else {
        assert_eq!(final_scan["status"], "complete", "{final_scan}");
    }
    assert_eq!(
        rpc.call("scan_cancel", json!({"jobId":third}))["status"],
        final_scan["status"]
    );

    let preview_args = json!({"path":target,"kind":"rust_target"});
    let preview = rpc.call("cleanup_preview", preview_args.clone());
    assert_eq!(preview["state"], "planning");
    let ready = poll(
        || rpc.call("cleanup_status", json!({"jobId":preview["jobId"]})),
        "state",
        &["planning"],
    );
    assert_eq!(ready["state"], "ready", "{ready}");
    assert_eq!(ready["planId"], preview["jobId"]);
    assert_eq!(ready["plannedFiles"], 1);
    let second_preview = rpc.call("cleanup_preview", preview_args);
    let args = json!({"jobId":second_preview["jobId"]});
    let cancel = rpc.call("cleanup_cancel", args.clone());
    assert_eq!(cancel["jobId"], second_preview["jobId"]);
    if cancel["state"] == "planning" {
        assert_eq!(cancel["cancellationRequested"], true);
    }
    let result = poll(
        || rpc.call("cleanup_status", args.clone()),
        "state",
        &["planning"],
    );
    assert!(
        matches!(result["state"].as_str(), Some("ready" | "cancelled")),
        "{result}"
    );
    assert_eq!(rpc.call("cleanup_cancel", args), result);
    assert_eq!(fs::read(artifact).unwrap(), contents);

    rpc.call_error(
        "cleanup_execute",
        json!({"planId":""}),
        "Invalid argument planId",
    );
    if cfg!(target_os = "macos") {
        let policy = rpc.call("get_cleanup_disposition", json!({}));
        assert_eq!(policy, json!({"mode":"permanent","revision":"default"}));
        rpc.call_error(
            "search_applications",
            json!({"limit":201}),
            "Invalid argument limit (expected integer 1..=200)",
        );
        rpc.call_error(
            "preview_app_uninstall",
            json!({"paths":[]}),
            "Invalid argument paths",
        );
        rpc.call_error(
            "execute_app_uninstall",
            json!({"planId":"unused","selectedIds":["app"],"mode":"permanent","confirmed":false}),
            "Confirm the exact items and cleanup disposition",
        );
    }
    rpc.finish();
}
