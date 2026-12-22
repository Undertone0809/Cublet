# Cublet changelog

## 0.8.1 · 2026-12-22

- **Fix real-host `disk_reclaim` blockers (`go-build`, Xcode `DerivedData`, `includeTriage` timeout & Home discovery)**:
  - Raise the standalone `~/Library/Caches/go-build` root entry budget from 260 to 512 (while preserving the strict allowlist and `<= 256` hex-shard check) so real Go caches containing Cublet's `.msm-cleanup-*` staging dirs no longer fail with 0 B reclaimed.
  - Permanently retain SwiftPM `SourcePackages/checkouts` and `SourcePackages/repositories` inside Xcode `DerivedData` while safely cleaning `Build/`, `Index.noindex/`, `Logs/`, `ModuleCache.noindex/`, `SourcePackages/artifacts/`, and healthy sibling projects, transparently listing all retained subtrees in preview and execute receipts.
  - Reuse fresh warm indexes in `disk_reclaim(..., includeTriage: true)` instead of forcing `refresh: true`, add Home-wide compatible warm-index discovery hints with developer-directory priority, and batch Darwin `libproc` process checks across 4 parallel read-only preview workers. On an 8.71M-file Mac Home (Apple M4 Pro, macOS 26.6.2, APFS), combined Home triage + reclaim preview drops from a 15 s polling timeout (3.24 GB found in 0.8.0) to **1.8–4.4 s synchronous `ready`** uncovering **24.6–29.9 GB** of safe developer caches.
- **Warm-cache L2/L3 visibility & instant cold-start inventory fallback**:
  - Run the 9 known L3/AI probes (WeChat, `Docker.raw`, Hugging Face, Ollama, Cursor `state.vscdb`, Photos, etc.) and bounded `Downloads/*.{dmg,pkg,xip}` enumeration on the warm-cache `disk_inspect` path, sort candidates descending by physical size, filter `<10 MiB` embedded `.app/` sub-plugin noise, and clear stale sparse-file entries when live metadata shows a file is no longer sparse (~189 ms warm Home triage).
  - Attach instant fixed L1/L2/L3 inventory and `coldStart: true` on the first `state: "running"` response during uncached cold starts so standalone `cublet-mcp` users get immediate actionable storage guidance within seconds while the full background scan finishes.
- **Slim `cublet` Agent Skill v3.1 (15 lines / 1.6 KB) & MCP instruction single source of truth**:
  - Consolidate protocol parameter rules (including default warm triage and no-shell-recheck guidance) into MCP `initialize.instructions`, fix the `refresh` default in `references/mcp-tools.md`, and trim `SKILL.md` by 59% (3,898 B → 1,591 B), cutting `R4` growth-attribution median tokens by 41% vs v0.8.0 (`84.8k → 50.3k` across N=3 trials, median 0 extra shell commands).

Available for Apple Silicon and Intel Macs running macOS 13 or later (both Desktop App and standalone MCP kernel).

## 0.8.0 · 2026-12-22

- **MCP v2: 4-tool intent-compiled synchronous protocol**: Replace the 16-tool asynchronous polling surface with 4 intent-level tools (`disk_inspect`, `disk_reclaim`, `app_uninstall`, `job_status`) under `--mcp [--allow-cleanup]` (and 2 tools under `--profile cleanup`). Inline synchronous waits (`waitMs` default 15 s, max 60 s, non-blocking `0` still supported), removal of duplicate `structuredContent` serialization, and compact relative-path payloads shrink `tools/list` schema overhead by 66% (10,108 B → 3,479 B) and cut real-world MCP wire payloads by 62×–490×.
- **Native guarded L1 ecosystem cleaners (13 providers) & Darwin `libproc` activity guard**: Expand `disk_reclaim` beyond Rust `target/` and Go build caches to cover verified rebuildable developer caches (`xcode_derived_data`, `homebrew_cache`, `cargo_cache` `.crate` tarballs, `npm_cache`, `pnpm_cache`, `yarn_cache`, `bun_cache`, `pip_cache`, `uv_cache`, `cocoapods_cache`, `gradle_cache`). Replace repeated global `lsof` invocations with a native parallel Darwin `libproc` check covering open vnode descriptors, process working/root directories, and memory-mapped files (~83 ms idle check), paired with interpreter-hosted package-manager detection (`python`/`node`/`java`/`ruby`), Git tracked-file provenance verification, and persisted cross-process cleanup freshness boundaries.
- **Instant smart-cached triage & Desktop warm-start reuse**: Default `disk_inspect` reuses recent large-tree indexes (including read-only warm-start from the Desktop app's `CUBT v1` cache when available and fresher than the latest cleanup/uninstall boundary) and indexes fixed L1 cache roots in milliseconds. On an 8.71M-file real Mac Home (Apple M4 Pro, macOS 26.6.2, APFS), live triage completes in ~1.2 s with a 5.4 KB payload (vs 2.63 MB in 0.7.2).
- **Ultra-Lean `cublet` Agent Skill v3 & verified RSI benchmarks**: Streamline the bundled `cublet` Skill from ~7.9 KB to ~3.3 KB with 24/24 (100%) query-routing accuracy. Across real APFS multi-stack and 8.71M-file host evaluations in Codex, MCP v2 + Skill v3 reduces typical tasks from 35–78 MCP calls to **1 MCP call**, cuts tokens by **4.8×–8.7× vs v0.7.2** and **1.5×–2.1× vs bare shell**, and completes real Mac Home read-only audits in **35.4 s–43.9 s** where bare shell hits the 240 s timeout. (On small 12k–100k file fixtures where `du` finishes in ~1.5 s on NVMe, end-to-end agent latency remains bounded by LLM reasoning turns at 1.2×–1.6× faster than bare shell.)
- **Desktop GUI & CLI**: Update AI Connections guidance copy for the 4-tool MCP v2 surface while keeping Desktop GUI IPC and standalone CLI commands (`--install-skill`, `--print-config`, `--doctor`, `--set-disposition`) unchanged.

Available for Apple Silicon and Intel Macs running macOS 13 or later (both Desktop App and standalone MCP kernel).

## 0.7.2 · 2026-12-16

- Open **Feedback** from the sidebar or Settings to report a bug or performance issue, request a feature, ask a question, or share other feedback. Attach up to five optional screenshots and track submissions from this device in **My feedback**.
- Review the non-personal device information before sending or turn it off. Cublet collects no local paths, file names, or scan data as feedback telemetry.

## 0.7.1 · 2026-12-15

- **File-level FSEvents & self-verifying dense-directory ledger (`CUBD v1`)**: Upgrade native macOS FSEvents tracking to file-level notifications (`kFSEventStreamCreateFlagFileEvents`) with bounded per-directory and global collapse, paired with an optional lazy-seekable `.dense.cubd` companion for flat directories with 1,024+ files (such as Chromium/Electron/WeChat `Cache_Data` folders with 27k–129k files). Single-file cache churn now updates via targeted metadata verification in ~2–5 ms instead of re-enumerating 127k+ cold APFS vnodes (previously 1.4–3.5 s per directory), with automatic fail-closed fallback on hardlinks, subdirectories, case-only APFS renames, exclusions, or integrity mismatches.
- **Hardware-accelerated `CC_SHA256` & 8-way parallel `CUBT v1` codec**: Switch macOS `CUBT` integrity hashing from pure-software SHA-256 to Apple CommonCrypto hardware SHA-256 and stream LZ4 block compression/decompression in bounded 8-frame parallel batches while preserving exact `CUBT v1` format compatibility, cutting cold-restart load time nearly in half and shrinking background `.tree.cubt` persistence to ~260–280 ms.
- **Eliminate real-host 0.7.0 incremental regressions (hardlinks, 512 MiB cache budget & background sync)**:
  - Index hardlink aliases by parent directory and parallelize external-inode `lstat` checks, cutting multi-million-file hardlink reconciliation from ~20 s to ~1–3 ms.
  - Actively trim stale snapshots before admitting `.tree.cubt` and protect the active `.tree.cubt` generation inside the 512 MiB cache limit so large 2M+ directory trees persist reliably across restarts instead of falling back to full scans.
  - Keep background auto-sync in memory with a 30 s cadence and 5 min disk-flush throttle (preserving pinned growth baselines while eliminating `retained-snapshot` churn and 90%+ background CPU loops), recover live `UserDropped` gaps from `.fseventsd` history while keeping `KernelDropped` fail-closed, and gracefully drain deferred disk writes on desktop quit and MCP reload/EOF.
- **Verified real-host M4 Pro benchmarks (Home + `/Applications`, 8.71M files / 2.09M dirs, 484 MiB real cache within 512 MiB limit)**:
  - **20-run in-session incremental refresh**: 20/20 incremental, `elapsedMs` P50 **86 ms** / P95 **258 ms** (end-to-end wall P50 **145 ms** = **685x**, P95 **319 ms** = **312x** faster than 0.6.6's 99.3 s baseline).
  - **Cold-restart reopen**: instant cached open in **5.7–6.9 ms**, followed by 3/3 incremental catch-up in **599–963 ms** (`wall` median **805 ms** = **123x** faster than 99.3 s, RSS **717 MiB**).
  - **Idle background watcher (35 s live host)**: **0.0% CPU**, zero `retained-snapshot` spam, `.tree.cubt` (59.8 MiB) and `.dense.cubd` (9.8 MiB) retained cleanly within the 512 MiB cache limit.

Paired measurements were collected on an Apple M4 Pro (macOS 26.6.2, APFS) with full byte-total, hardlink, and application parity against forced complete rescans; timings vary by disk layout, active writes, and Mac model.

Available for Apple Silicon and Intel Macs running macOS 13 or later (both Desktop App and standalone MCP kernel).

## 0.7.0 · 2026-12-14

- **Standalone headless MCP kernel (`cublet-cleaner`) with zero desktop dependency**: Port application discovery, uninstall previews, execution, and retry receipts into pure Rust inside `cublet-cleaner`, so all 16 Full MCP tools (and 2 Compact tools) run natively from a single ~6.6 MB signed macOS binary without installing `Cublet.app` or Electron. Install standalone via `brew install undertone0809/tap/cublet-mcp` or the standalone macOS tarball.
- **Headless CLI & embedded Agent Skill**: Add `cublet-cleaner --install-skill`, `--print-config [claude-code|codex|cursor|json]`, `--doctor`, `--set-disposition permanent|trash` (local CLI only, never exposed as an MCP tool), `--version`, and `--help`, with both `SKILL.md` and `references/mcp-tools.md` embedded inside the binary.
- **macOS FSEvents persistent incremental scan engine & compact `CUBT v1` tree**: Replace full-filesystem re-walks on refresh with native CoreServices FSEvents catch-up (`kFSEventStreamCreateFlagFullHistory` + same-volume barrier synchronization) backed by an LZ4-compressed parent-ID directory arena (`CUBT v1`) capable of retaining 5,000,000+ directories without dropping the index on large developer disks.
- **Background live sync in Space Explorer**: Keep a lightweight native FSEvents watcher running while Cublet is open, automatically applying incremental patches in the background and refreshing the displayed treemap without blocking navigation or forcing foreground spinners. Explicit **Complete rescan** remains available in Scan Details.
- **Faster cold scans & verified real-host speedups**: Scale native `getattrlistbulk` concurrency up to 8 workers on multi-core Apple Silicon Macs. On an Apple M4 Pro: `/Applications` (628k files / 123k dirs) drops from 3.52 s repeat refresh in 0.6.6 to 55 ms live incremental refresh (64x faster) and 92 ms cold-reopen incremental catch-up; a full Home + Applications scope (8.86M files / 2.10M dirs) drops from 99.3 s in 0.6.6 to 53.8 s cold scan and 607 ms live incremental refresh (~163x faster).

Available for Apple Silicon and Intel Macs running macOS 13 or later (both Desktop App and standalone MCP kernel).

## 0.6.6 · 2026-12-11

- Fix real-host macOS process reference guards that caused Rust and Go build-cache cleanups to fail with zero bytes deleted when terminals (`/usr/bin/login`, `/bin/ps`), exiting zombie processes (`SZOMB`), or unrelated processes with deleted working directories were running. Active build detection, symlink/rename vnode checks, and fail-closed protections for arbitrary processes remain intact.
- Support standalone macOS Go build caches (`~/Library/Caches/go-build`) in both `cleanup_preview`/`cleanup_execute` and `reclaim_space` without requiring a `go.mod`/`go.work` ancestor, while retaining Go 1.25 cached executable subdirectories and active `go build` sessions safely.
- Prune dependency and VCS directories (such as `node_modules`, `.git`, `.venv`, and `.pnpm-store`) during multi-repo Rust/Go cache discovery so large project workspaces do not exhaust the entry budget prematurely, and return explicit bounds (`0..=2000`) when `waitMs` validation fails.
- Switch the default AI Connection MCP profile from 2-tool Compact mode to 16-tool Full mode (`--mcp --allow-cleanup`) so connected agents can use Cublet's fast disk scan, growth comparison, cache preview/cleanup, and reviewed app uninstall out of the box (preserving read-only opt-in for existing read-only setups).
- Upgrade the bundled `cublet` Agent Skill with goal-driven cleanup tiers (exhausting verified rebuildable L1 dev caches and L2 redundant build outputs before ever surfacing L3 personal media/WeChat/stateful stores), tighter APFS/growth accounting, and complete Codex/Claude Code CLI setup snippets.

Available for Apple Silicon and Intel Macs running macOS 13 or later.

## 0.6.5 · 2026-12-09

- Serve deep-directory drill-downs, wide-folder pagination, and disk capacity reads in Space Explorer directly from the local SQLite index. In paired M4 Pro benchmarks, repeated deep drill-downs drop from 408 ms to 0.37 ms, cold-reopen deep drill-downs from 418 ms to 0.75 ms, and 5,000-item folder pagination from 130 ms to 29 ms.
- Upgrade the local scan cache to CUBC v4 so reopening saved snapshots is much faster (52k-folder cold reload drops from 72 ms to 3.8 ms, ~19x faster). Existing 0.6.4 caches rebuild cleanly once after upgrading, adding roughly 100 ms to initial large-tree indexing and ~10% to cache size; downgrading to 0.6.4 ignores the newer format and rescans safely without data loss.
- Speed up scans without Full Disk Access (Basic Mode 100k-file scan drops from 1,138 ms to 119 ms, ~9.6x faster) and skewed directory trees (39k-folder tree from 1,024 ms to 670 ms). Cold full scans on large APFS trees remain bounded by macOS filesystem I/O (a 630k-file `/Applications` pass improves from 4.02 s to 3.43 s).
- Parse macOS `Info.plist` metadata directly in-process instead of spawning `plutil`, speeding up cold Applications discovery by 2.2x to 3.7x (113-app batch parsing from 40 ms to 6.7 ms) and fixing missed detection of apps such as `Stocks.app`.
- Memoize Space Explorer treemap tiles and isolate hover tooltip positioning so moving across dense maps triggers zero tile DOM updates.

Paired measurements were collected against 0.6.4 on an Apple M4 Pro (macOS 26.6.2, APFS) with zero difference in byte totals, hard-link accounting, or application matches; timings vary by disk layout and Mac model.

Available for Apple Silicon and Intel Macs running macOS 13 or later.

## 0.6.4 · 2026-12-07

- Bundle the official `cublet` Agent Skill (`skills/cublet/`) covering everyday macOS disk triage, APFS reclamation verification, and safe Cublet Cleaner MCP workflows.
- Automatically publish version-matched Skill snapshots under `~/.local/share/cublet/` and keep `~/.agents/skills/cublet` plus detected local agent client directories in sync on launch and upgrade, without overwriting existing custom Skill folders or requiring manual maintenance.
- Add `cublet-cleaner --skill` and `--skill-path` CLI commands to inspect the bundled Skill guide directly from the installed binary.
- Simplify the AI Connections view to stay quiet during normal operation and surface a single inline notice only when app install location, local directory permissions, or preserved custom/older Skill links need attention.

Available for Apple Silicon and Intel Macs running macOS 13 or later.

## 0.6.3 · 2026-12-04

- Declare explicit boolean values for all four standard MCP tool annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`) across all 17 Cublet Cleaner tools, backed by unit and stdio integration test coverage.
- Add zero-telemetry Community & Feedback links in Settings for GitHub Issues, X, and the public repository.
- Show retained Cublet Cleaner (MCP) scans in Growth with measured added, removed, and net allocation.
- Allow explicitly selecting app-name Application Support folders in uninstall previews, and remove cache usage attribution from Applications.
- Harden desktop request handling and update runtime dependencies.

Available for Apple Silicon and Intel Macs running macOS 13 or later.

## 0.6.2 · 2026-11-22

- Retry transient macOS directory read interruptions so a brief interruption does not prevent a scan from being saved.
- Keep the last complete scan during refresh, including when cache space is tight.
- Growth shows the latest saved scan time and offers a retry when the scan is incomplete or could not be saved.

Available for Apple Silicon and Intel Macs running macOS 13 or later.

## 0.6.1 · 2026-11-21

- Uninstall previews show a single notice with the paths of confirmed app copies. Precisely matched related files stay selectable when an unrelated discovery source has incomplete coverage.
- Appearance follows macOS by default. Light and Dark overrides are still available and existing explicit preferences are kept.
- The bundled Cublet Cleaner reports the app version. Existing connections started with this release can switch to the new worker after future app updates, once accepted work has safely finished.

## 0.6.0 · 2026-11-21

- Search Applications directly by name or path. The results distinguish installed copies, renamed backups and discovered builds.
- Review related caches, preferences and app data before uninstalling. Shared or unverified items show why they are protected.
- Application uninstall defaults to permanent deletion. Select Move to Trash in Settings to retain items in Finder Trash.
- Review failed items again after a partial uninstall. Advanced Cublet Cleaner connections can search, preview and run explicitly authorized application cleanup with the same preference.
