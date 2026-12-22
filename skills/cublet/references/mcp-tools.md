# Cublet Cleaner MCP Tools and Setup Reference

Cublet Cleaner runs locally over stdio as a standalone binary or inside `Cublet.app`.

- Bundled executable: `/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner` (or `~/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner`)
- Compatible alias: `/Applications/Cublet.app/Contents/Resources/bin/codex-core`
- Local-only: no HTTP endpoint and no telemetry. Scans, SQLite history, and cleanup receipts stay on the local Mac.

## Install & First-Run Check

- **Desktop** — `brew install --cask undertone0809/tap/cublet` (or download from `https://cublet.cc`). Move `Cublet.app` into `/Applications` and launch once to auto-sync the `cublet` Skill.
- **Standalone** — `brew install undertone0809/tap/cublet-mcp` (zero Electron). Use `cublet-cleaner --doctor`, `--install-skill`, and `--print-config codex|claude-code|cursor|json --allow-cleanup`.
- **User-only disposition** — `cublet-cleaner --set-disposition permanent|trash` (or desktop Settings). Agents must never change this setting.

## Profiles

- **Default unified profile (`--mcp --allow-cleanup`)**: 4 intent-compiled macOS tools (`disk_inspect`, `disk_reclaim`, `app_uninstall`, `job_status`). Omit `--allow-cleanup` for read-only / preview-only mode.
- **Optional cleanup-only profile (`--mcp --profile cleanup --allow-cleanup`)**: 2 tools (`disk_reclaim`, `job_status`).

## CLI and Config Setup Snippets

### Codex CLI (`~/.codex/config.toml` or `codex mcp add`)

```bash
codex mcp add cublet-cleaner -- /Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner --mcp --allow-cleanup
```

```toml
[mcp_servers.cublet-cleaner]
command = "/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner"
args = ["--mcp", "--allow-cleanup"]
```

### Claude Code CLI (`claude mcp add`)

```bash
claude mcp add cublet-cleaner -- /Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner --mcp --allow-cleanup
```

### Generic JSON (Cursor, Claude Desktop, Windsurf, etc.)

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

## MCP v2 Tool Inventory (Synchronous Inline Wait by Default)

| Tool | Modes / Actions | Key Arguments & Contract |
| --- | --- | --- |
| `disk_inspect` | `triage` (default), `browse`, `growth` | `path?`, `mode?`, `jobId?`, `baselineId?`, `refresh?` (triage defaults to a recent large index, pass `true` to force a live rescan), `allowProtected?`, `limit?` (`1–200`, default `15`), `offset?`, `waitMs?` (`0–60000`, default `15000`). One-shot volume headroom, APFS local snapshots, FDA status, cleanup disposition, compact relative-path `top` consumers, `sparseFiles`, `unreadable`, pre-classified `candidates` (`l1Native`/`l1Manual`/`l2Review`/`l3Protected`), and inline `growth`. Running scans with `coldStart: true` show preliminary fixed candidates. |
| `disk_reclaim` | `preview` (default), `execute` (`--allow-cleanup`) | `mode?`, `scope?` or `paths?` (`1–32`), `includeTriage?` (`boolean`, default `false` — returns pre-clean triage + cleanup receipt in one call), `providers?` (`rust_target`, `go_build_cache`, `xcode_derived_data`, `homebrew_cache`, `cargo_cache`, `npm_cache`, `pnpm_cache`, `yarn_cache`, `bun_cache`, `pip_cache`, `uv_cache`, `cocoapods_cache`, `gradle_cache`), `reclaimBytes?` (additional free bytes), `targetAvailableBytes?` (total volume free bytes), `waitMs?` (`0–60000`, default `15000`). Enforces OS flock, native Darwin `libproc` open-FD & live process, Git-tracked, symlink, and Move-to-Trash guards. |
| `app_uninstall` | `search`, `preview`, `execute` (`--allow-cleanup`) | macOS only. `action` (required), `query?`, `refresh?`, `limit?`, `paths?` (`1–20`), `retryPlanId?`, `planId?`, `selectedIds?`, `mode?` (`permanent` \| `trash`), `confirmed?` (must be `true` for `execute`). `preview` surfaces `uncheckedSharedData` for mandatory disclosure before asking confirmation. |
| `job_status` | wait / cancel | `jobId` (required), `waitMs?` (`0–60000`, default `15000`), `cancel?`, `limit?`. Continues waiting on or cancels any `disk_inspect` or `disk_reclaim` job that exceeded `waitMs`. |

The L1 `cargo_cache` provider cleans only `.crate` archives under `.cargo/registry/cache`. Cublet leaves unpacked packages in `.cargo/registry/src` and local dependencies in `.cargo/git/checkouts` intact.
