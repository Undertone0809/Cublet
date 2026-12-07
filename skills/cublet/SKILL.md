---
name: cublet
description: Use for macOS disk space analysis, diagnosing what silently grew, safely reclaiming space from rebuildable Rust target or Go build caches, checking APFS available versus allocated space, reviewing and uninstalling macOS apps with related files, or setting up the local Cublet Cleaner stdio MCP. Skip Cublet MCP when the user names exact project-local generated directories to delete directly.
metadata:
  managed_by: "cublet-app"
---

# Cublet

Cublet is a local macOS disk analyzer and guarded cleanup companion (`cublet-cleaner` stdio MCP). Route each request by user intent and the exact MCP tools advertised in this session.

## 1. Route by User Intent First

- **Exact project-local cleanup** (the user names specific generated directories in one project, such as `build/`, `dist/`, or `node_modules/`): inspect and handle only those explicitly named paths locally, then verify. Skip Mac-wide scanning and do not call Cublet MCP unless the user asks for it.
- **Open-ended disk shortage or "what grew?"** (for example: "Mac disk is almost full", "reclaim 20 GiB", "build/export failed for lack of space", or "what ate disk space this week?"): orient on the affected volume first, use Cublet MCP read-only/history tools when available instead of unbounded `du`/`find` loops, clear the least disruptive authorized candidates first, and verify remaining space.
- **Targeted Rust or Go build-cache recovery**: use Cublet's guarded native cleanup (`reclaim_space` in compact profile, or `cleanup_preview` then `cleanup_execute` in full profile) strictly within the user-authorized scope.
- **Application search and clean uninstall**: use `search_applications`, `preview_app_uninstall`, explicit user review, and `execute_app_uninstall` (full profile only).

## 2. Check Advertised MCP Tools and Setup

Inspect the tools advertised by `tools/list` in the current client before calling them. Never assume which profile is active:

- **Compact cleanup profile** (`--mcp --profile cleanup --allow-cleanup`): advertises `reclaim_space` and `cleanup_status` (only `cleanup_status` without `--allow-cleanup`). Here `cleanup_status` takes `operationId` and supports optional `waitMs` and `cancel`.
- **Full profile on macOS** (`--mcp --allow-cleanup`): advertises 16 tools — scan/growth (`storage_status`, `scan`, `scan_poll`, `scan_view`, `scan_list`, `scan_growth`, `scan_history`, `scan_cancel`), cache preview/execute (`cleanup_preview`, `cleanup_status`, `cleanup_cancel`, `cleanup_execute`), and application uninstall (`search_applications`, `get_cleanup_disposition`, `preview_app_uninstall`, `execute_app_uninstall`). Without `--allow-cleanup`, `cleanup_execute` and `execute_app_uninstall` are omitted (14 tools). Here `cleanup_status` takes `jobId`.

If no Cublet MCP tools are loaded:

1. Check whether `/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner` (or `~/Applications/Cublet.app/...`) exists.
2. Guide the user to open **Cublet → AI connections → Connection instructions**, or configure the local stdio server directly (see [MCP tools and setup reference](references/mcp-tools.md)).
3. When Cublet.app updates, it automatically refreshes its managed skill snapshot and symlinks. If you are reading a manually copied skill after an upgrade, run `cublet-cleaner --skill` to print the installed binary's embedded guide.

## 3. Authorization, Safety, and Evidence Rules

- **Connection never authorizes deletion.** Obtain clear user authorization for the exact scope, goal, and rebuild or data-loss impact before calling `reclaim_space`, `cleanup_execute`, or `execute_app_uninstall`.
- **Least disruptive work first; stop at the goal.** Clear authorized rebuildable caches before proposing anything with user-data, offline, or re-login cost. Once the target available space is verified, stop.
- **Evidence before proposing unapproved candidates.** If authorized caches do not close the gap, inspect other categories for verifiable evidence of actual usage, plausible net recovery, and data impact. Present what supports the recommendation and what would be lost, then ask **one specific decision question**. Never infer disposability from file age alone, never promote protected or unknown objects, and if evidence supports no worthwhile safe option, report the remaining shortfall honestly.
- **Respect native guards.** Never bypass active-build, Cargo-lock, Git-tracked, hard-link, or shared-data protections with raw `rm -rf`.
- **Honor cleanup mode (Permanent vs Move to Trash):**
  - `reclaim_space` and `cleanup_execute` permanently remove eligible build-cache outputs (rebuilds regenerate them). If Cublet desktop Settings is set to **Move to Trash**, these tools intentionally report a cleanup-mode conflict because moving items to Trash does not free APFS space. Surface the conflict clearly instead of working around it.
  - Application uninstall honors the mode returned by `preview_app_uninstall` / `get_cleanup_disposition`, distinguishes multiple app copies by exact path, requires `confirmed: true` with user-selected `selectedIds`, and keeps app-name-only Application Support folders unchecked by default until reviewed.

## 4. Honest Space, Volume, and Polling Accounting

- **Check the affected volume:** `storage_status` reports the Home volume's free space. If the shortage is on another volume or system-wide, confirm the target volume first.
- **`targetAvailableBytes` is a total, not a delta:** for `reclaim_space`, pass the desired **total** available bytes on the scope volume (including margin for ongoing writes), not merely the bytes to delete.
- **Separate allocation from observed free space:** always report **deleted allocated bytes** separately from **observed available volume delta**. APFS clones, local snapshots, hard links, Trash retention, and concurrent writes can cause net available space to differ from deleted allocation.
- **Report coverage and limits plainly:** never treat restricted/inaccessible paths or incomplete scans as empty. State skipped scopes, stale baselines, retained items, and partial receipts directly.
- **Poll efficiently:** use `waitMs` on compact `reclaim_space` / `cleanup_status` and poll `scan_poll` or `cleanup_status` only while running. Do not keep polling solely for `optional_history_refresh`.

## References

- [MCP tools, profiles, and setup reference](references/mcp-tools.md) — full tool inventory for both profiles, argument contracts, and local stdio configuration.
