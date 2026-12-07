# Cublet Cleaner MCP Tools and Setup Reference

Cublet bundles a local stdio MCP server inside `Cublet.app`:

- Recommended executable: `/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner`
- Compatible alias: `/Applications/Cublet.app/Contents/Resources/bin/codex-core`
- No HTTP endpoint or telemetry. Scans, SQLite history, and cleanup receipts stay on the local Mac. Paths and metadata returned through MCP are visible to the client's chosen AI provider.

## Stdio Configuration

### Compact cleanup profile (default in Cublet UI)

Best when the agent mainly needs goal-driven Rust/Go cache recovery with minimal tool overhead:

```json
{
  "mcpServers": {
    "cublet-cleaner": {
      "command": "/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner",
      "args": ["--mcp", "--profile", "cleanup", "--allow-cleanup"]
    }
  }
}
```

### Full profile (scan, growth diff, cache preview/execute, app uninstall)

Use when the agent also needs read-only space scans, growth comparisons, or reviewed macOS app uninstall:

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

Omit `--allow-cleanup` for strictly read-only/preview operation.

## Tool Inventory (17-Tool Union Across Profiles)

Always inspect `tools/list` in the active session to see which profile is loaded.

### Compact profile (`--mcp --profile cleanup [--allow-cleanup]`)

| Tool | Required flag | Key arguments & contract |
| --- | --- | --- |
| `reclaim_space` | `--allow-cleanup` | `scope` (authorized directory, may contain nested repos), `targetAvailableBytes` (desired **total** available bytes on the volume), optional `providers` (`["rust_target"]` default, or include `"go_build_cache"`), optional `waitMs`. Permanently deletes eligible outputs; conflicts if Settings uses Move to Trash. |
| `cleanup_status` | always | `operationId`, optional `waitMs`, optional `cancel` (`boolean`). Reads durable execution receipt, retained reasons, and observed volume delta. |

### Full profile on macOS (`--mcp [--allow-cleanup]`)

#### Space, scan, and growth history (read-only / audit)

| Tool | Key arguments & contract |
| --- | --- |
| `storage_status` | No arguments. Measures Home volume free space and session capacity. |
| `scan` | Optional `path`, `allowProtected`, `refresh`, `mode` (`auto` \| `full`). Starts or reuses a bounded scan job; start with the smallest useful scope. |
| `scan_poll` | `jobId`, optional `offset`, `limit`. Reads progress and largest rows without blocking; never infer absence from partial coverage. |
| `scan_view` | `jobId`, `path`, optional `source` (`baseline` \| `current`), `offset`, `limit`. Browses measured directory without launching a recursive walk. |
| `scan_list` | `jobId`, `path`, optional `source`, `afterPath`, `limit`. Pages live direct children; names and sizes alone never authorize cleanup. |
| `scan_growth` | `jobId`, optional `path`, `baselineId`, `offset`, `limit`. Compares retained complete same-policy scans; growth is endpoint allocation, not guaranteed free-space recovery. |
| `scan_history` | `jobId`, optional `offset`, `limit`. Lists retained complete measurements and timestamps. |
| `scan_cancel` | `jobId`. Cancels the active audit while preserving usable historical baseline. |

#### Build-cache preview and execution

| Tool | Required flag | Key arguments & contract |
| --- | --- | --- |
| `cleanup_preview` | always | `kind` (`rust_target` \| `go_build_cache`), `path`. Metadata-only preview; explain rebuild cost and confirm exact scope before executing. |
| `cleanup_status` | always | `jobId` (note: full profile uses `jobId`, whereas compact profile uses `operationId`). Reads preview or durable execution receipt. |
| `cleanup_cancel` | always | `jobId`. Requests cooperative cancellation and preserves partial receipts. |
| `cleanup_execute` | `--allow-cleanup` | `planId`. Permanently deletes only the server-held short-lived plan after explicit user authorization; conflicts if Settings uses Move to Trash. |

#### Application discovery and reviewed uninstall (macOS)

| Tool | Required flag | Key arguments & contract |
| --- | --- | --- |
| `search_applications` | always | Optional `query`, `refresh`, `offset`, `limit`. Read-only discovery distinguishing copies by exact path. |
| `get_cleanup_disposition` | always | No arguments. Reads desktop Settings mode (`permanent` or `trash`). |
| `preview_app_uninstall` | always | `paths` (exact app bundle paths), optional `retryPlanId`. Read-only plan listing bundle and optional related files; app-name-only Application Support matches start unchecked. |
| `execute_app_uninstall` | `--allow-cleanup` | `planId`, `selectedIds`, `mode` (must match the preview's active mode), `confirmed: true`. Executes only authorized items; stale plans or mode changes require a fresh preview. |

## CLI Skill Inspection and Updates

- `cublet-cleaner --skill` prints the exact `SKILL.md` embedded into the installed binary with a `[cublet:skill] version <version>` header and `[cublet:skill] end of guide` trailer.
- `cublet-cleaner --skill-path` prints the verified canonical resource directory inside the installed `Cublet.app` bundle.
- `cublet-cleaner --mcp-version` prints the packaged App version.
- When an installed `Cublet.app` in `/Applications/Cublet.app` or `~/Applications/Cublet.app` updates and launches, it atomically publishes the new skill snapshot under `~/.local/share/cublet/releases/` and switches `~/.local/share/cublet/skills/cublet` so linked agent directories (`~/.agents/skills/cublet` and detected client directories) stay up to date automatically without clobbering custom user directories.
