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

const TIMEOUT: Duration = Duration::from_secs(30);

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

fn detached(root: &Path) -> Command {
    let bin = root.join("standalone prefix/bin/cublet-cleaner");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    if !bin.exists() {
        fs::copy(env!("CARGO_BIN_EXE_codex-core"), &bin).unwrap();
    }
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut cmd = Command::new(bin);
    cmd.current_dir(root)
        .env("HOME", home)
        .env("MSM_DISK_CACHE_ROOT", root.join("cache"))
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("NODE_PATH")
        .env_remove("NODE_OPTIONS");
    cmd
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
        let mut process = detached(root)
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
fn detached_full_profile_calls_every_tool_with_owned_fixtures() {
    let fixture = Fixture::new();
    let mut rpc = Rpc::start(&fixture.0, &["--allow-cleanup"]);
    let home = fixture.0.join("home");
    let tools = rpc.request("tools/list", json!({}));
    assert_eq!(
        tools["tools"].as_array().unwrap().len(),
        if cfg!(target_os = "macos") { 16 } else { 12 }
    );
    rpc.call_error(
        "set_cleanup_disposition",
        json!({"mode":"trash"}),
        "Unknown or disabled tool",
    );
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
    assert_eq!(fs::read(&artifact).unwrap(), contents);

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
    let execution = rpc.call("cleanup_execute", json!({"planId":ready["planId"]}));
    assert_eq!(execution["operation"], "execute");
    let receipt = poll(
        || rpc.call("cleanup_status", json!({"jobId":execution["jobId"]})),
        "state",
        &["running", "measuring"],
    );
    assert_eq!(receipt["planId"], ready["planId"]);
    if receipt["state"] == "completed" {
        assert_eq!(receipt["deletedFiles"], 1, "{receipt}");
        assert!(!artifact.exists());
    } else {
        assert_eq!(receipt["deletedFiles"], 0, "{receipt}");
        assert_eq!(fs::read(&artifact).unwrap(), contents);
        assert!(
            receipt["error"]
                .as_str()
                .is_some_and(|s| s.contains("inspection")
                    || s.contains("process")
                    || s.contains("permitted")),
            "{receipt}"
        );
    }
    #[cfg(target_os = "macos")]
    standalone_app_flow(&mut rpc, &home);
    rpc.finish();
}

#[cfg(target_os = "macos")]
fn standalone_app_flow(rpc: &mut Rpc, home: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let app = home.join("Applications/Cublet Track B Detached Fixture.app");
    let exe = app.join("Contents/MacOS/StandaloneFixture");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        app.join("Contents/Info.plist"),
        r#"<plist version="1.0"><dict>
        <key>CFBundleIdentifier</key><string>org.cublet.detached.fixture</string>
        <key>CFBundlePackageType</key><string>APPL</string>
        <key>CFBundleExecutable</key><string>StandaloneFixture</string>
        <key>CFBundleName</key><string>Detached Fixture</string>
        </dict></plist>"#,
    )
    .unwrap();
    let found = rpc.call(
        "search_applications",
        json!({"query":"org.cublet.detached.fixture","refresh":true}),
    );
    let row = found["applications"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == json!(app))
        .unwrap_or_else(|| panic!("{found}"));
    assert_eq!(row["name"], "Detached Fixture");
    assert_eq!(row["bundleBytesKnown"], true);
    let preview = rpc.call("preview_app_uninstall", json!({"paths":[app]}));
    let item = &preview["items"][0];
    assert_eq!(item["path"], json!(app));
    assert_eq!(item["evidence"], "verified-independent-bundle", "{preview}");
    assert_eq!(preview["mode"], "permanent");
    let args = json!({"planId":preview["planId"],"selectedIds":[item["id"]],"mode":"permanent","confirmed":true});
    let mut invalid = args.clone();
    invalid["selectedIds"] = json!(["forged"]);
    rpc.call_error("execute_app_uninstall", invalid, "请选择预览中的项目");
    let result = rpc.call("execute_app_uninstall", args.clone());
    assert_eq!(rpc.call("execute_app_uninstall", args), result);
    // A restricted runner may prohibit /bin/ps. Only accept the precise
    // fail-closed receipt if the runner independently denies that probe.
    if !Command::new("/bin/ps")
        .args(["-axww", "-o", "comm="])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        assert_eq!(item["blockedReason"], "无法确认应用运行状态，请重新预览");
        assert_eq!(
            result,
            json!({"mode":"permanent","movedAppPaths":[],"movedPaths":[],"failures":[{"path":app,"message":item["blockedReason"]}]})
        );
        assert!(exe.exists());
    } else {
        assert_eq!(
            result,
            json!({"mode":"permanent","movedAppPaths":[app],"movedPaths":[app],"failures":[]})
        );
        assert!(!app.exists());
    }
}

fn cli(root: &Path, args: &[&str]) -> String {
    let output = detached(root).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn standalone_cli_version_config_doctor_and_local_only_disposition() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    assert_eq!(cli(root, &["--version"]), cli(root, &["--mcp-version"]));
    assert_eq!(cli(root, &["--help"]), cli(root, &["-h"]));
    assert!(cli(root, &["-h"]).contains("--install-skill"));
    assert!(cli(root, &["--skill"]).contains(include_str!("../../skills/cublet/SKILL.md")));
    let config: Value = serde_json::from_str(&cli(root, &["--print-config"])).unwrap();
    let exe = root.join("standalone prefix/bin/cublet-cleaner");
    assert_eq!(
        config,
        json!({"mcpServers":{"cublet-cleaner":{"command":exe,"args":["--mcp"]}}})
    );
    let cursor: Value = serde_json::from_str(&cli(
        root,
        &[
            "--print-config",
            "cursor",
            "--allow-cleanup",
            "--profile",
            "cleanup",
        ],
    ))
    .unwrap();
    assert_eq!(
        cursor["mcpServers"]["cublet-cleaner"]["args"],
        json!(["--mcp", "--profile", "cleanup", "--allow-cleanup"])
    );
    let toml = cli(root, &["--print-config", "codex", "--profile", "full"]);
    assert!(toml.contains("[mcp_servers.cublet-cleaner]") && toml.contains(r#"args = ["--mcp"]"#));
    let claude = cli(root, &["--print-config", "claude-code", "--allow-cleanup"]);
    assert_eq!(
        claude.trim(),
        format!(
            "claude mcp add cublet-cleaner -- '{}' --mcp --allow-cleanup",
            exe.display()
        )
    );
    let on_path = detached(root)
        .env("PATH", exe.parent().unwrap())
        .args(["--print-config", "json"])
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&on_path.stdout).unwrap()["mcpServers"]["cublet-cleaner"]
            ["command"],
        "cublet-cleaner"
    );
    for mode in ["trash", "permanent"] {
        assert!(cli(root, &["--set-disposition", mode]).contains(mode));
        let report = cli(root, &["--doctor"]);
        for expected in [
            "standalone",
            "Cache directory:",
            "Full Disk Access:",
            &format!("Cleanup disposition: {mode}"),
        ] {
            assert!(report.contains(expected), "{report}");
        }
    }
    for args in [
        &["--set-disposition", "other"][..],
        &["--mcp", "--set-disposition", "trash"],
        &["--print-config", "--profile", "oops"],
        &["--install-skill", "--target", "other"],
    ] {
        assert!(!detached(root).args(args).output().unwrap().status.success());
    }
}
#[test]
fn standalone_skill_install_is_atomic_managed_and_prefix_aware() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    let target = |name: &str| root.join(format!("home/.{name}/skills/cublet"));
    let codex = target("codex");
    fs::create_dir_all(&codex).unwrap();
    let guide = codex.join("SKILL.md");
    let custom = "---\nname: custom\n---\nmanaged_by: \"cublet-app\"\n";
    fs::write(&guide, custom).unwrap();
    let conflict = detached(root).arg("--install-skill").output().unwrap();
    assert!(!conflict.status.success());
    assert_eq!(fs::read_to_string(&guide).unwrap(), custom);
    assert!(!target("agents").exists());
    cli(root, &["--install-skill", "--target", "codex", "--force"]);
    assert!(!target("claude").exists());
    fs::write(
        &guide,
        "---\nmetadata:\n  managed_by: \"cublet-cleaner\"\n---\n",
    )
    .unwrap();
    cli(root, &["--install-skill", "--target", "all"]);
    cli(root, &["--install-skill"]);
    for name in ["agents", "codex", "claude"] {
        let dir = target(name);
        assert_eq!(
            fs::read_to_string(dir.join("SKILL.md")).unwrap(),
            include_str!("../../skills/cublet/SKILL.md")
        );
        assert_eq!(
            fs::read_to_string(dir.join("references/mcp-tools.md")).unwrap(),
            include_str!("../../skills/cublet/references/mcp-tools.md")
        );
        assert_eq!(fs::read_dir(dir.parent().unwrap()).unwrap().count(), 1);
    }
    let packaged = root.join("standalone prefix/share/cublet/skills/cublet");
    fs::create_dir_all(packaged.parent().unwrap()).unwrap();
    fs::rename(codex, &packaged).unwrap();
    assert_eq!(
        cli(root, &["--skill-path"]).trim(),
        packaged.to_str().unwrap()
    );
    fs::write(packaged.join("references/mcp-tools.md"), "tampered").unwrap();
    assert!(!detached(root)
        .arg("--skill-path")
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn legacy_rpc_and_worker_modes_still_serve_detached() {
    let fixture = Fixture::new();
    for (flags, request) in [
        (
            &[][..],
            json!({"id":1,"method":"get_cleanup_disposition","params":{}}),
        ),
        (
            &["--mcp-worker"][..],
            json!({"jsonrpc":"2.0","id":1,"method":"cublet/worker-status"}),
        ),
    ] {
        let mut child = detached(&fixture.0)
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["id"], 1);
        if flags.is_empty() {
            assert_eq!(reply["result"]["mode"], "permanent")
        } else {
            assert_eq!(reply["result"]["busy"], false)
        }
    }
}

#[test]
fn skill_install_preserves_desktop_links_and_unrelated_user_files() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let root = &fixture.0;
    cli(root, &["--install-skill", "--target", "agents"]);
    let managed = root.join("home/.agents/skills/cublet");
    let codex = root.join("home/.codex/skills/cublet");
    fs::create_dir_all(codex.parent().unwrap()).unwrap();
    symlink(&managed, &codex).unwrap();
    cli(root, &["--install-skill", "--target", "codex"]);
    assert_eq!(fs::read_link(&codex).unwrap(), managed);
    fs::write(managed.join("notes.txt"), "custom content").unwrap();
    cli(root, &["--install-skill", "--target", "agents"]);
    let backup = fs::read_dir(managed.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path().join("notes.txt"))
        .find(|p| p.is_file())
        .unwrap();
    assert_eq!(fs::read_to_string(backup).unwrap(), "custom content");
    let redirected = root.join("home/.claude");
    symlink(root, &redirected).unwrap();
    assert!(!detached(root)
        .args(["--install-skill", "--target", "claude", "--force"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!root.join("skills").exists());
}
