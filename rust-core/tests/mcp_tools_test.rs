use serde_json::{json, Value};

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
        .env_remove("CUBLET_AGENT_SCAN_DIR")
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
}

impl Rpc {
    fn start_with_inventory(root: &Path, flags: &[&str]) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let path = root.join("fixture-ps");
        fs::write(
            &path,
            format!("#!/bin/sh\necho '{} /bin/fixture'\n", unsafe {
                libc::getuid()
            }),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        Self::start(root, flags)
    }
    fn start(root: &Path, flags: &[&str]) -> Self {
        let home = root.join("home");
        let temp = root.join("tmp");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&temp).unwrap();
        let mut command = detached(root);
        let override_dir = root.join("agent-scan-override");
        if override_dir.is_dir() {
            command.env("CUBLET_AGENT_SCAN_DIR", override_dir);
        }
        let inventory = root.join("fixture-ps");
        if inventory.exists() {
            command.env("CUBLET_PS_PROGRAM", inventory);
        }
        let mut process = command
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
        };
        let initialized = rpc.request(
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"mcp-tools-test","version":"1"}}),
        );
        assert_eq!(initialized["protocolVersion"], "2025-11-25");
        assert_eq!(initialized["serverInfo"]["name"], "cublet-cleaner");
        let instructions = initialized["instructions"].as_str().unwrap();
        assert!(instructions.contains("Skip preview"));
        if !flags.contains(&"--profile") {
            assert!(instructions.contains("includeTriage=true"));
            assert!(instructions.contains("omit refresh"));
            assert!(instructions.contains("refresh=true"));
            assert!(instructions.contains("STRICT TWO-TURN RULE"));
            assert!(instructions.contains("uncheckedSharedData"));
            assert!(instructions.contains("ask for confirmation again"));
        }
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
        assert!(result.get("structuredContent").is_none());
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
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
    for flags in [
        &[][..],
        &["--allow-cleanup"],
        &["--profile", "cleanup"],
        &["--profile", "cleanup", "--allow-cleanup"],
    ] {
        let fixture = Fixture::new();
        let mut rpc = Rpc::start(&fixture.0, flags);
        let result = rpc.request("tools/list", json!({}));
        println!("{flags:?} tools/list {} bytes", result.to_string().len());
        assert!(result.to_string().len() <= 5000);
        let tools = result["tools"].as_array().unwrap();
        let mut expected = vec!["disk_reclaim", "job_status"];
        if !flags.contains(&"--profile") {
            expected.push("disk_inspect");
            if cfg!(target_os = "macos") {
                expected.push("app_uninstall")
            }
        } else {
            rpc.call_error("disk_inspect", json!({}), "Unknown or disabled tool");
        }
        assert_eq!(tools.len(), expected.len());
        for name in expected {
            assert!(tools.iter().any(|t| t["name"] == name));
        }
        rpc.call_error("disk_reclaim", json!({}), "Provide scope or paths");
        if !flags.contains(&"--allow-cleanup") {
            rpc.call_error(
                "disk_reclaim",
                json!({"mode":"execute","scope":fixture.0}),
                "Invalid argument mode",
            );
        }
        // The fixture Home itself is under protected /private. Use a scoped
        // temporary workspace for this profile test, independent of host FDA.
        let workspace = fixture.0.join("home/workspace");
        fs::create_dir(&workspace).unwrap();
        let preview = rpc.call(
            "disk_reclaim",
            json!({"scope":workspace,"providers":["pip_cache"],"includeTriage":!flags.contains(&"--profile")}),
        );
        assert_eq!(preview["state"], "ready");
        assert_eq!(
            preview.get("triage").is_some(),
            !flags.contains(&"--profile")
        );
        assert_eq!(
            rpc.call("job_status", json!({"jobId":preview["operationId"]})),
            preview
        );
        rpc.finish();
    }
}

#[test]
fn unsupported_triage_requests_never_start_cleanup() {
    let expected =
        "includeTriage: true requires a scope and the default profile with disk_inspect enabled";
    for flags in [
        &["--allow-cleanup"][..],
        &["--profile", "cleanup", "--allow-cleanup"],
    ] {
        let fixture = Fixture::new();
        let mut rpc = Rpc::start_with_inventory(&fixture.0, flags);
        let scope = fixture.0.join("home/workspace");
        let cache = scope.join(".npm/_cacache");
        fs::create_dir_all(&cache).unwrap();
        let file = cache.join("artifact");
        fs::write(&file, b"must survive").unwrap();
        for mode in ["preview", "execute"] {
            let mut args = json!({"mode":mode,"includeTriage":true,"paths":[cache],"waitMs":0});
            if flags.contains(&"--profile") {
                args["scope"] = json!(scope);
            }
            rpc.call_error("disk_reclaim", args, expected);
        }
        // The first valid request must still be operation 1.
        let preview = rpc.call("disk_reclaim", json!({"paths":[cache]}));
        assert!(
            preview["operationId"].as_str().unwrap().ends_with("-1"),
            "{preview}"
        );
        rpc.finish();
        assert_eq!(fs::read(file).unwrap(), b"must survive");
    }
}

#[test]
fn detached_full_profile_calls_every_tool_with_owned_fixtures() {
    use std::os::unix::{fs::PermissionsExt, io::AsRawFd};
    let fixture = Fixture::new();
    let root = &fixture.0;
    let home = root.join("home");
    let scope = home.join("workspace");
    let vault = scope.join("private-vault");
    let target = scope.join("old-api/target");
    let artifact = target.join("debug/deps/fixture.rlib");
    for p in [
        &vault,
        artifact.parent().unwrap(),
        &scope.join("web-app/node_modules"),
        &scope.join("Downloads"),
        &scope.join("Library/Developer/Xcode/Archives"),
        &scope.join("Library/Developer/CoreSimulator"),
    ] {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(
        scope.join("old-api/Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.0.0'\n",
    )
    .unwrap();
    fs::write(&artifact, b"owned").unwrap();
    fs::write(scope.join("Downloads/old.dmg"), b"installer").unwrap();
    let sparse = scope.join("vm-disk.raw");
    fs::File::create(&sparse).unwrap().set_len(2 << 30).unwrap();
    let lock = fs::File::create(target.join(".cargo-lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let dirs = [
        "Library/Developer/Xcode/DerivedData",
        "Library/Caches/Homebrew",
        ".npm/_cacache",
        "Library/Caches/pip",
    ];
    for dir in dirs {
        fs::create_dir_all(scope.join(dir)).unwrap();
        fs::write(scope.join(dir).join("cache.bin"), vec![1; 8192]).unwrap();
    }
    for i in 0..60 {
        let package = scope.join(format!("web-app/node_modules/pkg-{i}"));
        fs::create_dir(&package).unwrap();
        fs::write(package.join("index.js"), b"module").unwrap();
    }
    let mut rpc = Rpc::start_with_inventory(root, &["--allow-cleanup"]);
    fs::set_permissions(&vault, fs::Permissions::from_mode(0)).unwrap();
    let inspect = rpc.call("disk_inspect", json!({"path":scope,"limit":100}));
    assert_eq!(inspect["root"], json!(scope));
    let top = inspect["top"].as_array().unwrap();
    assert!(top.iter().any(|row| row["p"] == "web-app"));
    assert!(top
        .iter()
        .all(|row| !row["p"].as_str().unwrap().contains("node_modules/")));
    assert!(
        inspect["sparseFiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["p"] == "vm-disk.raw"),
        "{inspect}"
    );
    assert!(
        inspect["unreadable"]["samples"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["p"] == "private-vault"),
        "{inspect}"
    );
    let candidates = &inspect["candidates"];
    for key in ["l1Manual", "l2Review", "l3Protected"] {
        assert!(!candidates[key].as_array().unwrap().is_empty(), "{inspect}");
    }
    assert!(
        candidates["l1Native"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["p"] == "old-api/target" && r["active"] == true),
        "{inspect}"
    );
    let browse = rpc.call(
        "disk_inspect",
        json!({"mode":"browse","path":scope,"jobId":inspect["jobId"],"limit":2}),
    );
    assert!(browse.to_string().len() < 5000, "{browse}");
    rpc.call_error(
        "disk_reclaim",
        json!({"scope":scope,"paths":["x/../old-api/target"]}),
        "Path outside scope",
    );
    rpc.call_error(
        "disk_reclaim",
        json!({"paths":["old-api/target"]}),
        "Expected absolute paths",
    );
    let selected = rpc.call(
        "disk_reclaim",
        json!({"scope":scope,"paths":["old-api/target",target]}),
    );
    assert_eq!(selected["targets"].as_array().unwrap().len(), 1);
    assert_eq!(selected["targets"][0]["p"], "old-api/target");
    assert!(selected.get("triage").is_none());
    let preview = rpc.call("disk_reclaim", json!({"scope":scope}));
    assert_eq!(preview["state"], "ready", "{preview}");
    assert_eq!(preview["targets"].as_array().unwrap().len(), 5, "{preview}");
    assert!(preview["totalReclaimableBytes"].as_u64().unwrap() > 0);
    for dir in dirs {
        assert!(scope.join(dir).join("cache.bin").exists())
    }
    cli(root, &["--set-disposition", "trash"]);
    rpc.call_error("disk_reclaim",json!({"mode":"execute","scope":scope}),"Cleanup is set to Move to Trash. Moving these files would not satisfy a free-space goal. No files were changed. Do NOT bypass this guard with shell rm -rf or --set-disposition; explain why Move to Trash does not free APFS space and let the user switch Cublet Settings to Permanent deletion.");
    cli(root, &["--set-disposition", "permanent"]);
    let mut receipt = rpc.call(
        "disk_reclaim",
        json!({"mode":"execute","scope":scope,"waitMs":0,"includeTriage":true}),
    );
    if receipt["state"] == "running" {
        receipt = rpc.call("job_status", json!({"jobId":receipt["jobId"],"limit":100}));
    }
    fs::set_permissions(&vault, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(receipt["root"], json!(scope));
    let triage = &receipt["triage"];
    assert_eq!(triage["state"], "complete", "{receipt}");
    assert_ne!(triage["freshness"], "cached");
    assert!(triage["sparseFiles"].is_array());
    assert!(triage["unreadable"].is_object());
    assert!(triage["top"].as_array().unwrap().len() <= 12);
    for k in ["volume", "cleanupDisposition", "root"] {
        assert!(triage.get(k).is_none());
    }
    assert!(
        triage["candidates"]["l1Native"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["p"] == "Library/Caches/pip" && r["alloc"].as_u64().unwrap() > 0),
        "{triage}"
    );
    assert!(receipt["cleaned"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| dirs.contains(&r["p"].as_str().unwrap())));
    assert_eq!(receipt["deletedFiles"], 4, "{receipt}");
    assert_eq!(receipt["deletedLogicalBytes"], 32768);
    assert!(
        receipt["retained"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["p"] == "old-api/target" && r["disposition"] == "observed_active"),
        "{receipt}"
    );
    for dir in dirs {
        assert_eq!(fs::read_dir(scope.join(dir)).unwrap().count(), 0)
    }
    assert!(artifact.exists());
    assert!(sparse.exists());
    rpc.finish();
    #[cfg(target_os = "macos")]
    {
        let second = Fixture::new();
        let mut apps = Rpc::start(&second.0, &["--allow-cleanup"]);
        standalone_app_flow(&mut apps, &second.0.join("home"));
        apps.finish();
    }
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
        "app_uninstall",
        json!({"action":"search","query":"org.cublet.detached.fixture","refresh":true,"limit":100}),
    );
    let row = found["applications"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == json!(app))
        .unwrap_or_else(|| panic!("{found}"));
    assert_eq!(row["name"], "Detached Fixture");
    assert_eq!(row["bundleBytesKnown"], true);
    let preview = rpc.call("app_uninstall", json!({"action":"preview","paths":[app]}));
    let item = &preview["items"][0];
    assert_eq!(item["path"], json!(app));
    assert_eq!(item["evidence"], "verified-independent-bundle", "{preview}");
    assert_eq!(preview["mode"], "permanent");
    assert_eq!(found["cleanupDisposition"], "permanent");
    assert!(preview["uncheckedSharedData"].is_array());
    rpc.call_error(
        "app_uninstall",
        json!({"action":"execute","confirmed":false}),
        "Confirm the exact items and cleanup disposition",
    );
    let args = json!({"action":"execute","planId":preview["planId"],"selectedIds":[item["id"]],"mode":"permanent","confirmed":true});
    let mut stale = args.clone();
    stale["planId"] = json!("expired");
    rpc.call_error("app_uninstall",stale,"卸载预览已失效，请重新预览 (call app_uninstall(action='preview', paths=[...]) once, verify items/sizes/mode match what the user previously approved before executing; if anything changed, disclose changes and ask for confirmation again.)");
    let mut invalid = args.clone();
    invalid["selectedIds"] = json!(["forged"]);
    rpc.call_error("app_uninstall", invalid, "请选择预览中的项目");
    let applications = home.join("Applications");
    let before = rpc.call("disk_inspect", json!({"path":applications}));
    assert_eq!(before["state"], "complete", "{before}");
    let result = rpc.call("app_uninstall", args.clone());
    assert_eq!(rpc.call("app_uninstall", args), result);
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
        let mut restarted = Rpc::start(home.parent().unwrap(), &[]);
        let after = restarted.call("disk_inspect", json!({"path":applications,"refresh":false}));
        assert_eq!(after["state"], "complete", "{after}");
        assert_ne!(after["freshness"], "cached", "{after}");
        restarted.finish();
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

#[test]
fn inspect_reopens_persisted_snapshot_without_blocking_on_the_storage_lock() {
    let fixture = Fixture::new();
    let scope = fixture.0.join("home/workspace");
    let old = scope.join("before");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("data"), vec![1; 65536]).unwrap();
    let mut writer = Rpc::start(&fixture.0, &[]);
    let cold = writer.call(
        "disk_inspect",
        json!({"path":scope,"refresh":false,"waitMs":0}),
    );
    assert_eq!(cold["state"], "running", "{cold}");
    assert!(cold["jobId"].is_string());
    let first = writer.call("job_status", json!({"jobId":cold["jobId"]}));
    assert_eq!(first["state"], "complete", "{first}");
    assert!(
        first["top"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["p"] == "before"),
        "{first}"
    );
    writer.finish();

    // A live measurement would see the renamed directory. Keep the saved
    // snapshot locked until both zero-wait requests have returned.
    fs::rename(&old, scope.join("after")).unwrap();
    let mut reader = Rpc::start(&fixture.0, &[]);
    use std::os::fd::AsRawFd;
    let lock = ["cache", "home/Library/Caches", "xdg-cache"]
        .iter()
        .find_map(|base| {
            fs::File::open(
                fixture
                    .0
                    .join(base)
                    .join("com.zeeland.codex-storage-manager/agent-disk-scans/storage.lock"),
            )
            .ok()
        })
        .expect("fixture agent cache lock");
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let started = Instant::now();
    let pending = reader.call(
        "disk_inspect",
        json!({"path":scope,"refresh":false,"waitMs":0}),
    );
    assert_eq!(pending["state"], "running", "{pending}");
    let poll = reader.call("job_status", json!({"jobId":pending["jobId"],"waitMs":0}));
    assert_eq!(poll["state"], "running", "{poll}");
    assert_eq!(poll["jobId"], pending["jobId"]);
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "zero-wait requests blocked for {:?}",
        started.elapsed()
    );
    drop(lock);
    let cached = reader.call("job_status", json!({"jobId":pending["jobId"]}));
    assert_eq!(cached["state"], "complete", "{cached}");
    assert_eq!(cached["freshness"], "cached");
    assert!(cached["cacheAgeMs"].is_u64());
    assert_eq!(cached["top"], first["top"]);
    assert_eq!(cached["updatedAtMs"], first["updatedAtMs"]);
    assert_eq!(cached["updatedIso"], first["updatedIso"]);
    assert!(cached["updatedIso"].as_str().unwrap().ends_with('Z'));
    reader.finish();

    // A fresh audit after the restart must see the new name.
    let mut auditor = Rpc::start(&fixture.0, &[]);
    let running = auditor.call(
        "disk_inspect",
        json!({"path":scope,"refresh":true,"waitMs":0}),
    );
    assert_eq!(running["state"], "running", "{running}");
    assert!(running["jobId"].is_string());
    let fresh = auditor.call("job_status", json!({"jobId":running["jobId"]}));
    assert_eq!(fresh["volume"]["path"], json!(scope));
    assert!(fresh["volume"]["totalBytes"].as_u64().unwrap() > 0);
    assert!(fresh["fullDiskAccess"].is_string());
    assert!(fresh["cleanupDisposition"].is_string());
    assert_eq!(fresh["state"], "complete", "{fresh}");
    assert!(
        fresh["top"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["p"] == "after"),
        "{fresh}"
    );
    auditor.finish();
}

#[test]
fn inspect_presentations_sharing_one_snapshot_can_be_polled_out_of_order() {
    let fixture = Fixture::new();
    let scope = fixture.0.join("home/workspace");
    let nested = scope.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("data"), b"owned").unwrap();
    let mut rpc = Rpc::start(&fixture.0, &[]);
    let source = rpc.call("disk_inspect", json!({"path":scope}));
    assert_eq!(source["state"], "complete");
    let mut pending = vec![];
    for (mode, path) in [("triage", &scope), ("browse", &nested), ("growth", &scope)] {
        let row = rpc.call(
            "disk_inspect",
            json!({"jobId":source["jobId"],"mode":mode,"path":path,"waitMs":0}),
        );
        assert_eq!(row["state"], "running", "{row}");
        assert!(row["jobId"].is_string());
        assert!(
            !pending.contains(&row["jobId"]),
            "duplicate presentation ID {row}"
        );
        pending.push(row["jobId"].clone());
    }
    let growth = rpc.call("job_status", json!({"jobId":pending[2]}));
    assert!(growth["history"].is_array(), "{growth}");
    assert_eq!(growth["growth"]["status"], "no_baseline");
    let triage = rpc.call("job_status", json!({"jobId":pending[0]}));
    assert_eq!(triage["root"], json!(scope));
    assert!(triage["candidates"].is_object());
    assert!(triage.get("history").is_none());
    let browse = rpc.call("job_status", json!({"jobId":pending[1]}));
    assert_eq!(browse["root"], json!(nested));
    assert_eq!(browse["top"][0]["p"], "data");
    assert!(browse.get("candidates").is_none());
    rpc.finish();
}

#[test]
fn empty_directory_cleanup_invalidates_persisted_inspection() {
    let fixture = Fixture::new();
    let scope = fixture.0.join("home/workspace");
    let cache = scope.join(".npm/_cacache");
    fs::create_dir_all(cache.join("a/b")).unwrap();
    let mut writer = Rpc::start_with_inventory(&fixture.0, &[]);
    let before = writer.call("disk_inspect", json!({"path":scope}));
    assert_eq!(before["state"], "complete");
    writer.finish();
    let mut cleaner = Rpc::start(&fixture.0, &["--allow-cleanup"]);
    let hit = cleaner.call("disk_inspect", json!({"path":scope,"refresh":false}));
    assert_eq!(hit["freshness"], "cached", "{hit}");
    let receipt = cleaner.call("disk_reclaim", json!({"scope":scope,"mode":"execute"}));
    assert_eq!(receipt["deletedFiles"], 0, "{receipt}");
    assert_eq!(receipt["deletedDirs"], 2, "{receipt}");
    assert_eq!(receipt["cleaned"][0]["p"], ".npm/_cacache");
    assert!(cache.is_dir() && !cache.join("a").exists());
    cleaner.finish();
    let mut reader = Rpc::start(&fixture.0, &[]);
    let after = reader.call("disk_inspect", json!({"path":scope,"refresh":false}));
    assert_eq!(after["state"], "complete", "{after}");
    assert_ne!(after["freshness"], "cached", "{after}");
    reader.finish();
}

#[test]
fn inspect_rejects_a_pre_cleanup_disk_snapshot_even_when_no_job_was_loaded() {
    let fixture = Fixture::new();
    let scope = fixture.0.join("home/workspace");
    let agent_dir = fixture.0.join("agent-scan-override");
    fs::create_dir(&agent_dir).unwrap();
    let cache = scope.join(".npm/_cacache");
    let old = cache.join("before");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("data"), vec![1; 65536]).unwrap();
    let mut writer = Rpc::start_with_inventory(&fixture.0, &[]);
    let before = writer.call("disk_inspect", json!({"path":scope}));
    assert_eq!(before["state"], "complete");
    assert!(before["logicalBytes"].as_u64().unwrap() >= 65536);
    writer.finish();

    // Prove the overlapping snapshot survives a restart before exercising
    // the boundary, so a missing on-disk cache cannot make this test pass.
    let mut witness = Rpc::start(&fixture.0, &[]);
    let saved = witness.call("disk_inspect", json!({"path":scope,"refresh":false}));
    assert_eq!(saved["freshness"], "cached", "{saved}");
    assert_eq!(saved["updatedAtMs"], before["updatedAtMs"]);
    witness.finish();

    // Start a new session with no resident scan for either the cache or
    // its enclosing workspace. The first call is an exact-path mutation.
    let mut rpc = Rpc::start(&fixture.0, &["--allow-cleanup"]);
    let receipt = rpc.call("disk_reclaim", json!({"paths":[cache],"mode":"execute"}));
    assert_eq!(receipt["deletedFiles"], 1, "{receipt}");
    assert!(!old.exists());
    assert!(receipt.get("freshnessWarning").is_none(), "{receipt}");
    rpc.finish();
    let boundaries = agent_dir.join("cleanup-freshness/boundaries.json");
    assert!(boundaries.is_file());
    let mut rpc = Rpc::start(&fixture.0, &[]);
    fs::create_dir(scope.join("after")).unwrap();
    fs::write(scope.join("after/small"), b"new").unwrap();
    let fresh = rpc.call("disk_inspect", json!({"path":scope,"refresh":false}));
    assert_eq!(fresh["state"], "complete", "{fresh}");
    assert_ne!(fresh["freshness"], "cached", "{fresh}");
    assert!(
        fresh["top"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["p"] == "after"),
        "{fresh}"
    );
    assert!(fresh["logicalBytes"].as_u64().unwrap() < 65536, "{fresh}");
    rpc.finish();

    let mut reader = Rpc::start(&fixture.0, &[]);
    let hit = reader.call("disk_inspect", json!({"path":scope,"refresh":false}));
    assert_eq!(hit["freshness"], "cached", "{hit}");
    reader.finish();
    fs::write(&boundaries, b"{broken").unwrap();
    fs::rename(scope.join("after"), scope.join("after-corruption")).unwrap();
    let mut reader = Rpc::start(&fixture.0, &[]);
    let measured = reader.call("disk_inspect", json!({"path":scope,"refresh":false}));
    assert_eq!(measured["state"], "complete", "{measured}");
    assert_ne!(measured["freshness"], "cached");
    assert!(measured["top"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["p"] == "after-corruption"));
    reader.finish();
}

#[test]
fn inspect_growth_and_resume_use_compact_history() {
    let fixture = Fixture::new();
    let mut rpc = Rpc::start(&fixture.0, &[]);
    let path = fixture.0.join("scope");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("initial"), b"data").unwrap();
    let first = rpc.call("disk_inspect", json!({"path":path,"mode":"growth"}));
    assert_eq!(first["growth"]["status"], "no_baseline", "{first}");
    assert_eq!(first["volume"]["path"], json!(path));
    let file = path.join("added");
    fs::write(&file, vec![1; 102400]).unwrap();
    let mut second = rpc.call(
        "disk_inspect",
        json!({"path":path,"mode":"growth","waitMs":0}),
    );
    if second["state"] == "running" {
        second = rpc.call("job_status", json!({"jobId":second["jobId"]}));
    }
    assert_eq!(second["growth"]["status"], "ready", "{second}");
    assert_eq!(second["growth"]["baselineIso"], first["updatedIso"]);
    assert_eq!(second["growth"]["currentIso"], second["updatedIso"]);
    assert!(second["growth"]["netBytes"].as_i64().unwrap() > 0);
    assert_eq!(second["growth"]["topGrew"][0]["p"], "added");
    assert_eq!(second["history"].as_array().unwrap().len(), 2);
    assert!(second.get("baseline").is_none() && second.get("current").is_none());
    // Small files beyond the scan's largest-file sample must remain pageable.
    for i in 0..260 {
        fs::write(path.join(format!("tiny-{i:03}")), b"x").unwrap();
    }
    let capped = rpc.call(
        "disk_inspect",
        json!({"jobId":second["jobId"],"mode":"browse","limit":100}),
    );
    assert_eq!(capped["top"].as_array().unwrap().len(), 50);
    assert_eq!(capped["nextOffset"], 50);
    let page = rpc.call(
        "disk_inspect",
        json!({"jobId":second["jobId"],"mode":"browse","offset":259,"limit":2}),
    );
    assert_eq!(page["top"][0]["p"], "tiny-257", "{page}");
    assert_eq!(page["nextOffset"], 261);
    let last = rpc.call(
        "disk_inspect",
        json!({"jobId":second["jobId"],"mode":"browse","offset":261,"limit":2}),
    );
    assert_eq!(last["top"].as_array().unwrap().len(), 1);
    assert_eq!(last["top"][0]["p"], "tiny-259");
    assert!(last.get("nextOffset").is_none());
    rpc.finish();
}

#[test]
fn exact_paths_obey_activity_and_inspection_failures() {
    let fixture = Fixture::new();
    // Keep the executable fixed across requests. Only its inventory changes.
    use std::os::unix::fs::PermissionsExt;
    let program = fixture.0.join("fixture-ps");
    fs::write(
        &program,
        r#"#!/bin/sh
while IFS= read -r row; do
    [ "$row" = fail ] && exit 1
    echo "$row"
done < "${0%/*}/inventory"
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let mut rpc = Rpc::start(&fixture.0, &["--profile", "cleanup", "--allow-cleanup"]);
    let root = fixture.0.join(".npm/_cacache");
    fs::create_dir_all(&root).unwrap();
    let file = root.join("owned");
    fs::write(&file, b"data").unwrap();
    let uid = unsafe { libc::getuid() };
    let inventory = fixture.0.join("inventory");
    let args = json!({"paths":[root],"mode":"execute"});
    for (cmd, reason) in [
        (format!("{uid} /usr/local/bin/npm"), "observed_active"),
        (
            format!("{uid} /usr/bin/node /lib/npm/bin/npm-cli.js install"),
            "observed_active",
        ),
        ("fail".into(), "inspection_unavailable"),
    ] {
        fs::write(&inventory, format!("{cmd}\n")).unwrap();
        // Check the fixture itself before exercising the bounded production probe.
        let probe = Command::new(&program).output().unwrap();
        assert_eq!(probe.status.success(), cmd != "fail");
        if probe.status.success() {
            assert_eq!(probe.stdout, format!("{cmd}\n").as_bytes());
        }
        let receipt = rpc.call("disk_reclaim", args.clone());
        assert_eq!(receipt["retained"][0]["disposition"], reason, "{receipt}");
        assert_eq!(receipt["deletedFiles"], 0);
        assert!(file.exists());
    }
    fs::write(
        inventory,
        format!("{uid} /bin/npm-other\n{uid} node server.js npm\n{uid} codex clean npm cache\n{} /bin/npm\n", uid + 1),
    )
    .unwrap();
    let noop = rpc.call(
        "disk_reclaim",
        json!({"paths":[root],"mode":"execute","targetAvailableBytes":1}),
    );
    assert_eq!(noop["volume"]["goalReached"], true);
    assert!(file.exists());
    let receipt = rpc.call("disk_reclaim", args);
    assert_eq!(receipt["deletedFiles"], 1, "{receipt}");
    assert!(!file.exists());
    rpc.finish();
}

#[test]
fn reclaim_preview_reuses_large_triage_and_preserves_diagnostics() {
    let fixture = Fixture::new();
    let scope = fixture.0.join("home/workspace");
    let files = scope.join("before");
    fs::create_dir_all(&files).unwrap();
    // Exercise the actual default reuse threshold without forcing refresh=false.
    for i in 0..50_000 {
        fs::File::create(files.join(i.to_string())).unwrap();
    }
    fs::write(files.join("data"), vec![1; 65536]).unwrap();
    let mut writer = Rpc::start(&fixture.0, &[]);
    let first = writer.call("disk_inspect", json!({"path":scope,"limit":12}));
    assert_eq!(first["state"], "complete", "{first}");
    writer.finish();
    fs::rename(&files, scope.join("after")).unwrap();
    let mut reader = Rpc::start(&fixture.0, &[]);
    let receipt = reader.call(
        "disk_reclaim",
        json!({
            "mode":"preview","scope":scope,"includeTriage":true,"providers":["pip_cache"]
        }),
    );
    let triage = &receipt["triage"];
    assert_eq!(triage["freshness"], "cached", "{receipt}");
    assert_eq!(triage["updatedAtMs"], first["updatedAtMs"]);
    assert_eq!(triage["top"], first["top"]);
    assert!(triage["candidates"].is_object());
    assert!(triage["sparseFiles"].is_array());
    assert!(triage["unreadable"].is_object());
    reader.finish();
}

#[cfg(target_os = "macos")]
#[test]
fn home_preview_shorthand_resolves_before_triage_and_never_authorizes_execution() {
    let fixture = Fixture::new();
    let home = fixture.0.join("home");
    let sentinel = home.join("Library/Application Support/com.apple.TCC/TCC.db");
    fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
    fs::write(sentinel, b"fixture").unwrap();
    let mut rpc = Rpc::start_with_inventory(&fixture.0, &["--allow-cleanup"]);
    let preview = rpc.call(
        "disk_reclaim",
        json!({"scope":"~","mode":"preview","includeTriage":true}),
    );
    assert_eq!(preview["root"], json!(home));
    assert_eq!(preview["triage"]["state"], "complete", "{preview}");
    rpc.call_error(
        "disk_reclaim",
        json!({"scope":"~","mode":"execute"}),
        "Expected absolute paths",
    );
    rpc.finish();
}
