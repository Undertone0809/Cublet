# Cublet Cleaner MCP Tools and Setup Reference

Cublet Cleaner runs locally over stdio as a standalone binary or inside `Cublet.app`.

- Bundled executable: `/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner` (or `~/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner`)
- Compatible alias: `/Applications/Cublet.app/Contents/Resources/bin/codex-core`
- Local-only: no HTTP endpoint and no telemetry. Scans, SQLite history, and cleanup receipts stay on the local Mac. Paths and metadata returned through MCP are visible to the client's chosen AI provider.

## Install & First-Run Check

- **Standalone** — `brew install undertone0809/tap/cublet-mcp` or put the standalone `cublet-cleaner` binary on PATH. No desktop app or Electron is required. Run `cublet-cleaner --doctor` to check Full Disk Access, cache location and disposition.
- `cublet-cleaner --install-skill` installs the guide and reference for Agents, Codex and Claude. Use `--target agents|codex|claude` for one client. Only use `--force` to intentionally replace an unmanaged Skill.
- `cublet-cleaner --print-config claude-code|codex|cursor|json` defaults to Full preview. Add `--allow-cleanup` for execution or `--profile cleanup` for Compact. In the examples below, standalone users can replace the bundled path with `cublet-cleaner`.
- **User only** — choose `cublet-cleaner --set-disposition trash` or `cublet-cleaner --set-disposition permanent` in a local terminal, or use desktop Settings. Agents must never change the mode. Permanent deletion is irreversible.
- **Desktop** — install via Homebrew: `brew install --cask undertone0809/tap/cublet` (or download from `https://cublet.cc`).
- Move `Cublet.app` into `/Applications` (or `~/Applications`) and launch it once. Moving it out of `~/Downloads` enables automatic Skill snapshot syncing across detected clients.
- GUI instructions: open **Cublet → AI connections → Connection instructions**.

## Recommended Default: Full Profile

- **Full profile (`--mcp --allow-cleanup`)** matches the Cublet AI Connection setup. It provides 16 macOS tools for disk triage, growth comparison, cache cleanup, and reviewed app uninstall.
- **Full read-only / preview (`--mcp`)** provides 14 tools. It omits `cleanup_execute` and `execute_app_uninstall`.

### Optional minimal profile

- **Compact (`--mcp --profile cleanup --allow-cleanup`)** provides only `reclaim_space` and `cleanup_status` for goal-driven Rust/Go cache recovery. It does not advertise scans, growth diffs, or app uninstall.

## CLI and Config Setup Snippets

### Codex CLI (`codex mcp add` / `~/.codex/config.toml`)

```bash
# Full profile (recommended default)
codex mcp add cublet-cleaner -- /Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner --mcp --allow-cleanup

# Optional Compact profile (Rust/Go cache recovery only)
codex mcp add cublet-cleaner -- /Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner --mcp --profile cleanup --allow-cleanup

# Full read-only / preview only
codex mcp add cublet-cleaner -- /Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner --mcp
```

Equivalent `~/.codex/config.toml` entry (adjust `args` for compact or read-only):

```toml
[mcp_servers.cublet-cleaner]
command = "/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner"
args = ["--mcp", "--allow-cleanup"]
```

### Claude Code CLI (`claude mcp add`)

```bash
# Full profile (recommended default)
claude mcp add cublet-cleaner -- /Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner --mcp --allow-cleanup

# Optional Compact profile (Rust/Go cache recovery only)
claude mcp add cublet-cleaner -- /Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner --mcp --profile cleanup --allow-cleanup

# Full read-only / preview only
claude mcp add cublet-cleaner -- /Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner --mcp
```

### Generic JSON (`mcpServers` for Cursor, Claude Desktop, Windsurf, etc.)

```json
{
  "mcpServers": {
    "cublet-cleaner": {
      "command": "/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner",
      "args": ["--mcp", "--allow-cleanup"]
    }
  }
}
```

Use `["--mcp", "--profile", "cleanup", "--allow-cleanup"]` for Compact mode, or `["--mcp"]` for Full read-only mode.

## Tool Inventory (17-Tool Union Across Profiles)

Always inspect `tools/list` in the active session to see which profile is loaded.

### Compact profile (`--mcp --profile cleanup [--allow-cleanup]`)

| Tool | Required flag | Key arguments & contract |
| --- | --- | --- |
| `reclaim_space` | `--allow-cleanup` | `scope` (authorized directory, may contain nested repos or a standalone Go cache), `targetAvailableBytes` (desired **total** available bytes on the volume, not a delta), optional `providers` (`["rust_target"]` default, or include `"go_build_cache"`), optional `waitMs` (**integer `0–2000`, default `2000` — values > `2000` fail validation**). Permanently deletes eligible outputs; refuses with an `isError: true` Move-to-Trash error if Settings uses Move to Trash. |
| `cleanup_status` | always | `operationId`, optional `waitMs` (**integer `0–2000`, default `2000`**), optional `cancel` (`boolean`). Reads durable execution receipt, retained reasons, and observed volume delta. |

### Full profile on macOS (`--mcp [--allow-cleanup]`)

#### Space, scan, and growth history (read-only / audit)

| Tool | Key arguments & contract |
| --- | --- |
| `storage_status` | No arguments. Measures the resolved Home directory's volume (`overview.capacity.path`) free space and session capacity only. |
| `scan` | Optional `path`, `allowProtected`, `refresh`, `mode` (`auto` \| `full`). Starts or reuses a bounded scan job; start with the smallest useful scope. |
| `scan_poll` | `jobId`, optional `offset`, `limit`. Reads progress, coverage, unreadable issues, and largest rows without blocking; never infer absence from partial coverage. |
| `scan_view` | `jobId`, `path`, optional `source` (`baseline` \| `current`), `offset`, `limit`. Browses measured directory without launching a recursive walk. |
| `scan_list` | `jobId`, `path`, optional `source`, `afterPath`, `limit`. Pages live direct children; names and sizes alone never authorize cleanup. |
| `scan_growth` | `jobId`, optional `path`, `baselineId`, `offset`, `limit`. Compares retained complete same-policy scans; always cite baseline/current timestamps and excluded scopes. If no prior baseline exists, report honestly and use the current scan as baseline. |
| `scan_history` | `jobId`, optional `offset`, `limit`. Lists retained complete measurements and timestamps. |
| `scan_cancel` | `jobId`. Cancels the active audit while preserving usable historical baseline. |

#### Build-cache preview and execution

| Tool | Required flag | Key arguments & contract |
| --- | --- | --- |
| `cleanup_preview` | always | `kind` (`rust_target` \| `go_build_cache`), `path`. Read-only exact-cache preview. For default macOS Go cache, select `~/Library/Caches/go-build` by its absolute path. Explain rebuild cost and verify the plan is within the authorized scope before executing. |
| `cleanup_status` | always | `jobId` (full profile uses `jobId`, whereas compact profile uses `operationId`). Reads preview or durable execution receipt. |
| `cleanup_cancel` | always | `jobId`. Requests cooperative cancellation and preserves partial receipts. |
| `cleanup_execute` | `--allow-cleanup` | `planId`. Permanently deletes only the server-held short-lived plan after explicit user authorization; refuses with an `isError: true` Move-to-Trash error if Settings uses Move to Trash. |

#### Application discovery and reviewed uninstall (macOS)

| Tool | Required flag | Key arguments & contract |
| --- | --- | --- |
| `search_applications` | always | Optional `query`, `refresh`, `offset`, `limit`. Read-only discovery distinguishing copies by exact path. |
| `get_cleanup_disposition` | always | No arguments. Reads the shared local mode (`permanent` or `trash`). |
| `preview_app_uninstall` | always | `paths` (exact app bundle paths), optional `retryPlanId`. Read-only plan listing bundle and optional related files; app-name-only `Application Support` matches start unchecked — always disclose their exact path, size, and shared-data risk before asking to execute. |
| `execute_app_uninstall` | `--allow-cleanup` | `planId`, `selectedIds`, `mode` (must match the preview's active mode), `confirmed: true`. Executes only authorized items; stale plans or mode changes require a fresh preview. |

## CLI Skill Inspection and Updates

- `cublet-cleaner --skill` prints the exact `SKILL.md` embedded into the installed binary with a `[cublet:skill] version <version>` header and `[cublet:skill] end of guide` trailer.
- `cublet-cleaner --skill-path` prints the verified canonical resource directory inside `Cublet.app` or under `<prefix>/share/cublet/skills/cublet`. For a bare binary use `--install-skill`.
- `cublet-cleaner --version` (alias `--mcp-version`) prints the server version.
- When an installed `Cublet.app` in `/Applications/Cublet.app` or `~/Applications/Cublet.app` updates and launches, it atomically publishes the new skill snapshot under `~/.local/share/cublet/releases/` and switches `~/.local/share/cublet/skills/cublet` so linked agent directories (`~/.agents/skills/cublet` and detected client directories) stay up to date automatically without clobbering custom user directories.
