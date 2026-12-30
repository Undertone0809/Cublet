# Cublet

[简体中文](README.zh-CN.md) · [Website](https://cublet.cc/) · [MCP Setup](https://cublet.cc/mcp-disk-cleaner/) · [Benchmarks](https://cublet.cc/benchmarks/agent-mcp-vs-shell-cleanup/) · [Issues](https://github.com/Undertone0809/Cublet/issues) · [X (@zeewasd)](https://x.com/zeewasd) · [LINUX DO](https://linux.do)

**See what silently grew on your Mac — and let Claude Code or Codex clean build caches safely over local MCP.**

Open-source (MIT) macOS 13+ disk space analyzer powered by a native **Rust scanner**, local **SQLite scan-diff history**, and a **local stdio MCP server (`cublet-cleaner`)**.

```sh
# Desktop App + MCP
brew install --cask undertone0809/tap/cublet

# Standalone MCP kernel only (no Desktop App, zero-Electron native Rust binary)
brew install undertone0809/tap/cublet-mcp
cublet-cleaner --doctor && cublet-cleaner --print-config codex --allow-cleanup
```

*Apple Silicon & Intel · Signed & notarized · [Direct DMG download](https://cublet.cc/#download) · [APFS guide](https://cublet.cc/guides/apfs-purgeable-space/) · [Launch article](https://cublet.cc/blog/mac-disk-space/) · [Help](https://cublet.cc/help/) · [Release notes](https://cublet.cc/changelog/)*

- **Sub-second FSEvents incremental scans & live sync**: Persistent macOS FSEvents catch-up + compact LZ4 directory tree (`CUBT v1`, 5M+ dirs) keep Space Explorer fresh in the background, turning repeat refreshes on 11M-entry developer disks from ~99 s down to sub-second incremental updates.
- **Standalone MCP v2 kernel option**: Don't want a desktop app? Install `undertone0809/tap/cublet-mcp` to get all 4 synchronous intent-level MCP v2 tools (`disk_inspect`, `disk_reclaim`, `app_uninstall`, `job_status`; optional 2-tool `--profile cleanup` mode) and the slim embedded `cublet` Agent Skill (v3.1) in one zero-Electron Rust binary, plus `--install-skill`, `--print-config`, `--doctor`, and `--set-disposition`.
- **Growth diff**: Compare two saved scans of the same scope to pinpoint what actually spiked — not just what is largest today.
- **Safe local MCP cleanup (13 developer caches)**: Reuses warm indexes for ~0.2–1.2 s triage and 1.8–4.4 s cleanup previews on an 8.71M-file Mac Home (finishing end-to-end audits in ~35–50 s where bare shell times out at 240 s; on 12k–120k file workspaces, 1 MCP call saves ~40–50% tokens vs. shell while bounded by LLM turn latency), backed by native Darwin `libproc` active-build protection and explicit user authorization.
- **100% local analysis**: Zero telemetry. Reviewed app uninstall + APFS-aware receipts separating deleted allocation from observed available space.

![Cublet disk usage treemap in a native development app window with synthetic data](https://cublet.cc/images/cublet-launch-banner.webp)

[Features](#features) · [Performance](#performance) · [Install](#install) · [Build on macOS](#build-on-macos) · [Contribute](#contribute)

## Features

### See where your space goes

Space Explorer turns allocated disk usage into a proportional treemap. Select a block to inspect its path and usage, drill into folders, browse directory contents in a list, and reveal items in Finder before deciding what to do. Choose a useful scan scope, rescan for a fresh measurement, or stop a running scan.

macOS permissions determine coverage. You can start with basic access or enable Full Disk Access through the app’s guidance. Inaccessible locations and incomplete coverage are reported; they are not counted as empty folders.

![Space Explorer with a proportional treemap and directory navigation; native development build, synthetic data](https://cublet.cc/images/cublet-space.webp)

### Find what changed

Growth compares the latest completed scan with a retained measurement of the same scope. Investigate the folders that grew, drill into the comparison, and inspect added usage, removed usage and net change separately. Choose a retained baseline instead of guessing from today’s largest folders.

Open **MCP scan history** in Growth to see saved Cublet Cleaner scans by scope. When a previous compatible scan is available, the dialog shows the measured added, removed, and net allocation.

Comparison needs compatible completed scans. A missing baseline is shown explicitly, and older measurements can leave the shared local cache as its budget fills. Moves, renames and hard-link attribution can appear as changes; limited comparisons identify the portion they cover.

![Growth comparing retained measurements and highlighting folders that grew; native development build, synthetic data](https://cublet.cc/images/cublet-growth.webp)

### Bring your Agent, with your authorization

Cublet Cleaner exposes **4 synchronous intent-level MCP v2 tools** (`disk_inspect`, `disk_reclaim`, `app_uninstall`, and `job_status`, plus an optional 2-tool `--profile cleanup` mode) through **Model Context Protocol (MCP)**. Inside an authorized location, `disk_reclaim` natively covers **13 rebuildable developer caches**: Rust `target/`, Go build cache, Xcode `DerivedData` (permanently retaining SwiftPM `SourcePackages/checkouts` and `SourcePackages/repositories`), Homebrew, Cargo (`.cargo/registry/cache`), npm, pnpm, yarn, bun, pip, uv, CocoaPods, and Gradle.

Native parallel Darwin `libproc` checks skip active builds and open or memory-mapped files, while high-risk personal and runtime stores (such as WeChat, Photos, `Docker.raw`, Cursor `state.vscdb`, and Ollama/Hugging Face model weights) are reported read-only and never automatically deleted. Warm-index reuse delivers second-scale triage and cleanup previews (with instant fixed-root inventory on uncached cold starts), and operation receipts distinguish deleted allocation from observed APFS available space.

To connect, open **AI connections → Connection instructions** in the desktop app, then copy its setup prompt to your Agent. Use the executable and arguments supplied by your installed version; the client starts the local process over stdio. The app also shows cleanup history.

Cublet bundles a slim official `cublet` Agent Skill (v3.1, ~1.6 KB, in `skills/cublet/`). When installed in `/Applications/Cublet.app` or `~/Applications/Cublet.app`, Cublet automatically publishes a version-matched Skill snapshot under `~/.local/share/cublet/` and keeps `~/.agents/skills/cublet` plus detected local client skill links in sync on launch and upgrade, without overwriting custom user directories. You can also print the installed binary's embedded guide with `cublet-cleaner --skill`.

Connecting does not authorize deletion. Authorize the task and exact scope before execution. Build-cache recovery permanently removes eligible outputs, which future builds must regenerate. If Settings selects Trash, these tools report a cleanup-mode conflict. Application uninstall supports the selected permanent or Trash mode and requires explicitly authorized items.

Scans and their history stay on your Mac. MCP runs locally, but paths, metadata and receipts returned to your Agent may be processed by its chosen AI provider. See the [MCP setup guide & stdio JSON config](https://cublet.cc/mcp-disk-cleaner/) and [privacy information](https://cublet.cc/privacy/).

[![M8ven Score](https://m8ven.ai/badge/mcp/undertone0809-cublet-thj2eg?v=f8d6cc01889227aa1d05b8a7e9ded196)](https://m8ven.ai/mcp/undertone0809-cublet-thj2eg?s=readme)

### Review applications and related files

Search Applications by name or path. Full paths distinguish installed copies, renamed backups and discovered builds, so you can review the exact copy you intend to remove. Inspect the app bundle and optional related caches, preferences and app data before confirming the selected items.

Application Support folders that match only the app name are labeled and start unchecked. You can select them after reviewing the path. Cublet keeps shared data, containers with unverified ownership, and name-matched folders whose name is another installed app’s bundle identifier. Partial results list completed and failed items for another review before retrying.

**Application uninstall defaults to permanent deletion.** Choose **Move to Trash** in Settings if you want selected items retained in Finder Trash. Items in Trash still occupy disk space. Emptying Trash is a separate permanent action.

### Optional Codex tools and preferences

Review local Codex conversation data, linked Git worktrees and cleanup history. Conversation cleanup uses recovery copies; worktree removal has different effects and can discard local files after confirmation. Stop Codex before destructive actions and read the operation-specific warnings.

Settings include English and Simplified Chinese, appearance, disk access and application cleanup mode. Official builds check for and download updates from the release server. Locally packaged builds disable the official updater.

### Read the numbers correctly

| Term | Meaning |
| --- | --- |
| Allocated usage | Space attributed to scanned filesystem entries; it can differ from file size. |
| Available space | The volume’s observed free space; concurrent writes can change it during cleanup. |
| Growth | Change between comparable retained scans, within their measured coverage. |
| Recovered space | Observed available-space change after cleanup; it can differ from deleted allocation. |

APFS clones, snapshots and hard links may retain blocks after removal. A treemap describes the selected scope, which may cover only part of the disk.

## Performance

### Real-host MCP v2 (v0.8.1)

Measured on an Apple M4 Pro (macOS 26.6.2, APFS) with real filesystem fixtures and an 8.71M-file Mac Home directory:

- **Engine & warm-index layer**: Warm-index `disk_inspect` returns in **~0.2–1.2 s**, combined `disk_reclaim(..., includeTriage=true)` previews across all 13 native developer cache providers reach synchronous `ready` in **1.8–4.4 s**, uncached cold starts surface instant fixed-root inventory in **~3.6 s**, and compact MCP v2 payloads cut wire volume by **62×–490×** vs. v0.7.2.
- **End-to-end Agent tasks**: On an 8.71M-file Mac Home read-only audit, bare shell hits the 240 s timeout while Cublet finishes in **~35–50 s**. On smaller 12k–120k file workspaces where wall time is bounded by LLM reasoning turns (~10–15 s per turn), Cublet compresses routine work to **1 MCP call**, cuts tokens by **~40–50%** vs. bare shell (and **4.8×–8.6×** vs. v0.7.2), and enforces active-build locks, SwiftPM retention, Trash-mode respect, and two-turn app uninstall approval.

### Complete Agent cleanup tasks (paired APFS pilot)

In a controlled development evaluation on APFS, Cublet MCP used **about 73% less recovery time**, **58–66% fewer total tokens** and **31–50% fewer workload tokens** than the same Agent working through the shell.

![Controlled repeated-use APFS evaluation, Shell normalized to 100: Cublet MCP recovery time 27, total tokens 34–42, workload tokens 50–69; lower is better](docs/media/mcp-benchmark-en.png)

| Metric | Cublet MCP, Shell = 100 | Reduction |
| --- | ---: | ---: |
| Recovery time | 27 | About 73% |
| Total tokens | 34–42 | 58–66% |
| Workload tokens | 50–69 | 31–50% |

Six paired repeated-use comparisons covered three cases: nested Rust worktrees, changed scope with stale history, and ongoing writes. Each case uses the median of its paired MCP / Shell ratios. Recovery time includes Agent startup, reasoning and tool calls until sustained free-space recovery. Total tokens = input + output; workload tokens = uncached input + output. Chart ranges span the three case medians, normalized to Shell = 100. These are development results for the tested tasks, not a typical-performance guarantee. See the [method and scope](https://cublet.cc/blog/mac-disk-space/#inside-cublet).

### Native scanner development pilot

The Rust core uses macOS bulk metadata reads, bounded workers and a local SQLite index. Retained measurements support navigation and comparisons; a fresh scan still checks filesystem metadata across the scope.

| Synthetic fixture | Complete scan | Stored measurement restore |
| --- | ---: | ---: |
| 8,329 folders · 643 file entries | 193 ms | 21 ms |
| 52,009 folders · 4,003 file entries | 1,128 ms | 75 ms |

Medians of five cache lifecycles per fixture, measured on one Mac running macOS 26.6.2 in an optimized development build. Each first scan began with an empty 256 MiB application cache and a warm operating-system filesystem cache; restore used a new scanner process. Independent filesystem checks verified totals. These timings measure native scanner requests on the listed fixtures, not UI latency or typical real-world scan speed. [Method](https://cublet.cc/blog/mac-disk-space/#inside-cublet).

## Install

### Homebrew Cask (Recommended)

```sh
brew install --cask undertone0809/tap/cublet
```

### Signed DMG Installer

Download the Apple Silicon or Intel DMG from the [official download page](https://cublet.cc/#download), open it, and move Cublet to Applications. Check **Apple menu → About This Mac** if you are unsure which build to choose. Cublet requires macOS 13 or later.

Follow the app’s disk-access guidance. Full Disk Access is managed in **System Settings → Privacy & Security → Full Disk Access**; reopen Cublet if macOS requests it. [Installation and troubleshooting](https://cublet.cc/help/) · [APFS purgeable space guide](https://cublet.cc/guides/apfs-purgeable-space/) · [Rust target/ & Git worktree guide](https://cublet.cc/guides/rust-target-git-worktree-cleanup/).

## Build on macOS

Install Git, the Xcode Command Line Tools, Node.js 22 or later, and stable Rust with Cargo. Clone the repository so the packaging tools can record the exact source commit.

```sh
git clone https://github.com/Undertone0809/Cublet.git cublet
cd cublet
npm ci --include=dev
npm run build
cargo test --locked --manifest-path rust-core/Cargo.toml -- --test-threads=1

profile=$(mktemp -d "${TMPDIR:-/tmp}/cublet-dev.XXXXXX")
MSM_DISK_CACHE_ROOT="$profile/cache" CODEX_HOME="$profile/codex" \
  npm run electron:dev -- --user-data-dir="$profile/profile"
```

The isolated profile keeps development data separate when testing alongside an installed copy.

For an unsigned local app bundle:

```sh
rustup component add rust-docs
CSC_IDENTITY_AUTO_DISCOVERY=false npm run electron:package
```

The Rust documentation component provides the standard library license files included in the bundle. Local packages have the official updater disabled. To cross-build, install the matching Rust target and set `CUBLET_ARCH=arm64` or `CUBLET_ARCH=x64`.

## Contribute

Found Cublet useful or want support for another build cache (such as Bazel, Maven, Poetry, or `sccache`)? Star the repository, [open an issue](https://github.com/Undertone0809/Cublet/issues/new/choose), or share feedback with [@zeewasd on X](https://x.com/zeewasd) or the [LINUX DO community](https://linux.do).

Read [CONTRIBUTING.md](CONTRIBUTING.md) for tests and issue guidelines. Report vulnerabilities using the [private reporting instructions](SECURITY.md). Cublet is an independent project.

Cublet’s own code uses the [MIT License](LICENSE). The source and distributions retain [third-party notices](THIRD_PARTY_NOTICES.md).
