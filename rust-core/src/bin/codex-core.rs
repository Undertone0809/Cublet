use codex_storage_core::{mcp, rpc, skill};
use serde_json::json;
use std::{env, fs};

const HELP: &str = "Usage: cublet-cleaner [command]
  --mcp [--profile cleanup] [--allow-cleanup] [--shared-cache]
      Start stdio MCP. MCP v2 defaults to disk_inspect, disk_reclaim, job_status and (macOS) app_uninstall. Execution requires --allow-cleanup.
  --version, --mcp-version     Print the server version
  --skill                      Print the embedded guide
  --skill-path                 Locate the verified packaged Skill
  --install-skill [--target all|agents|codex|claude] [--force]
      Install the embedded Skill (default all). --force replaces unmanaged skills.
  --print-config [claude-code|codex|cursor|json] [--allow-cleanup] [--profile full|cleanup]
      Print client configuration (default JSON, Full, preview only)
  --doctor                     Check Full Disk Access, cache and cleanup settings
  --set-disposition permanent|trash
      Change the local cleanup setting. Permanent deletion cannot be undone.
  --help, -h                   Show this help
With no arguments, serve the legacy stdio RPC protocol.";

fn print_config(args: &[String]) -> Result<(), String> {
    let mut it = args.iter().map(String::as_str).peekable();
    let client = it.next_if(|s| !s.starts_with('-')).unwrap_or("json");
    let mut allow = false;
    let mut profile = None;
    while let Some(arg) = it.next() {
        match arg {
            "--allow-cleanup" if !allow => allow = true,
            "--profile" if profile.is_none() => {
                profile = Some(it.next().ok_or("Expected full|cleanup")?)
            }
            _ => return Err(HELP.into()),
        }
    }
    let mut flags = vec!["--mcp"];
    match profile.unwrap_or("full") {
        "cleanup" => flags.extend(["--profile", "cleanup"]),
        "full" => {}
        _ => return Err("Expected --profile full|cleanup".into()),
    }
    if allow {
        flags.push("--allow-cleanup")
    }
    let exe = env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| e.to_string())?;
    let path = env::var_os("PATH").unwrap_or_default();
    let on_path = env::split_paths(&path)
        .map(|dir| dir.join("cublet-cleaner"))
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
        .is_some_and(|p| p == exe);
    let command = if on_path {
        "cublet-cleaner"
    } else {
        exe.to_str().ok_or("Executable path is not UTF-8")?
    };
    match client {
        "claude-code" => {
            let quoted = if command
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
            {
                command.into()
            } else {
                format!("'{}'", command.replace('\'', "'\\''"))
            };
            println!(
                "claude mcp add cublet-cleaner -- {quoted} {}",
                flags.join(" ")
            );
        }
        "codex" => println!(
            "[mcp_servers.cublet-cleaner]\ncommand = {}\nargs = {}",
            json!(command),
            json!(flags)
        ),
        "cursor" | "json" => println!(
            "{:#}",
            json!({"mcpServers":{"cublet-cleaner":{"command":command,"args":flags}}})
        ),
        _ => return Err("Expected claude-code|codex|cursor|json".into()),
    }
    Ok(())
}

fn install(args: &[String]) -> Result<(), String> {
    let mut force = false;
    let mut target = None;
    let mut it = args.iter().map(String::as_str);
    while let Some(arg) = it.next() {
        match arg {
            "--target" if target.is_none() => {
                target = Some(it.next().ok_or("Missing Skill target")?)
            }
            "--force" if !force => force = true,
            _ => return Err(HELP.into()),
        }
    }
    for path in skill::install_skill(target.unwrap_or("all"), force)? {
        println!("Installed {}", path.display())
    }
    Ok(())
}

fn main() {
    #[cfg(feature = "benchmark")]
    if env::var_os("MSM_DISK_CACHE_ROOT").is_none() {
        eprintln!("codex-core: benchmark builds require MSM_DISK_CACHE_ROOT");
        std::process::exit(2);
    }
    let args: Vec<_> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("--mcp-version" | "--version") if args.len() == 1 => {
            println!("{}", mcp::server_version());
            Ok(())
        }
        Some("--help" | "-h") if args.len() == 1 => {
            println!("{HELP}");
            Ok(())
        }
        Some("--skill") if args.len() == 1 => {
            println!("{}", skill::guide_with_version());
            Ok(())
        }
        Some("--skill-path") if args.len() == 1 => {
            skill::installed_skill_path().map(|path| println!("{}", path.display()))
        }
        Some("--install-skill") => install(&args[1..]),
        Some("--print-config") => print_config(&args[1..]),
        Some("--doctor") if args.len() == 1 => mcp::doctor(),
        Some("--set-disposition") if args.len() == 2 => mcp::set_local_disposition(&args[1]),
        Some("--mcp") => mcp::run(&args[1..]),
        Some("--mcp-worker") => mcp::run_worker(&args[1..]),
        None => rpc::run(),
        _ => Err(HELP.into()),
    };
    if let Err(error) = result {
        eprintln!("codex-core: {error}");
        std::process::exit(1);
    }
}
