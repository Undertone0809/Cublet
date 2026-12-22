---
name: cublet
description: Diagnose macOS Mac-wide disk space and growth (System Data, Xcode, Docker, AI tools, Downloads), reclaim verified rebuildable caches across a Mac or workspace, compare APFS allocation and free space, review macOS app uninstall, or configure Cublet Cleaner MCP. Do NOT trigger for deleting an exact named path inside one project (such as ./build, ./dist, ./target, or ./node_modules), nor for non-macOS disks, RAM, Git history, or database maintenance.
metadata:
  managed_by: "cublet-app"
---

# Cublet

- **One-shot MCP v2 first**:
  - **Triage + cleanup together** ("摸清大头并清缓存"): call `disk_reclaim(scope=..., mode="execute", includeTriage=true)` **ONCE** — returns pre-clean triage (top consumers, sparse files, unreadable dirs, L3 protected) AND guarded cleanup receipt in a single call. Skip separate `disk_inspect`, `preview`, or post-clean checks.
  - **Explicit cache cleanup only**: call `disk_reclaim(scope=..., mode="execute")` **ONCE** directly (pass `reclaimBytes` or `targetAvailableBytes` when a space target is given). Never run a redundant `preview`, second inspect, or shell verify afterward.
  - **Read-only triage or growth**: call `disk_inspect(path=..., mode="triage"|"growth")` **ONCE** (omit `refresh` for fast triage so recent Mac-wide indexes return in ~1s; pass `refresh: true` only when a fresh live scan is needed). Calls wait inline; use `job_status` only if `state: "running"`. Never fall back to slow `du`/`find`.
- **L1 → L2 → L3 cleanup**:
  - **L1 (auto when cleanup requested)**: 13 native guarded providers (`rust_target`, `go_build_cache`, `xcode_derived_data`, `homebrew_cache`, `cargo_cache`, `npm_cache`, `pnpm_cache`, `yarn_cache`, `bun_cache`, `pip_cache`, `uv_cache`, `cocoapods_cache`, `gradle_cache`). For non-native L1 (`xcrun simctl delete unavailable`, verified idle `node_modules`/`.venv`), verify idle first.
  - **L2 (only if L1 falls short)**: Verified redundant `.dmg`/`.xip` installers or expired local build outputs. Never touch `Xcode/Archives`, source files, signing certs, or whole Git worktrees.
  - **L3 (hands off)**: Never auto-delete, propose while L1/L2 remain, or raw `rm -rf` WeChat/chat media, Photos, installed apps, `Docker.raw` (reclaim in Docker Desktop), running Cursor `state.vscdb`, Ollama `blobs/` (`ollama rm`), or Hugging Face weights.
- **Hard safety**: Never bypass active-lock, Git-tracked, symlink, or Move-to-Trash guards with raw `rm -rf`. On Move-to-Trash refusal, explain Trash does not free APFS space and how the user (never the agent) can switch to Permanent deletion. Pause with one focused question only when the request is vague/symptom-only, FDA/Trash blocks progress, or L1+L2 are exhausted with a gap (explicitly state WeChat/Photos were untouched).
- **Two-turn app uninstall**: Turn 1: `app_uninstall(action="search")` → `preview` on the intended copy only → report `mode`, default-checked items, and **every `uncheckedSharedData` / unchecked `Application Support` exact path, size, and shared-data risk** → stop and wait for user approval. Turn 2: `execute` with matching `planId`, `selectedIds`, `mode`, and `confirmed: true` (if `planId` expired after restart, re-run `preview` once and compare items/paths/sizes/mode against the user's approval before executing; if anything changed, disclose changes and ask for confirmation again).
- **Honest accounting & setup**: Report logical vs allocated bytes for sparse files, deleted allocated vs `observedDeltaBytes` (noting APFS snapshots/clones), unreadable blind spots, and exact `baselineAt`/`currentAt` timestamps (`no_baseline` = first baseline; never fabricate growth). If MCP is disconnected, check `/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner` (or `brew install --cask undertone0809/tap/cublet`) and copy setup from [references/mcp-tools.md](references/mcp-tools.md).
