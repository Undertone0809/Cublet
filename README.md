# Cublet

[简体中文](README.zh-CN.md) · [Website](https://cublet.cc/) · [MCP Setup](https://cublet.cc/mcp-disk-cleaner/) · [Benchmarks](https://cublet.cc/benchmarks/agent-mcp-vs-shell-cleanup/) · [Issues](https://github.com/Undertone0809/Cublet/issues) · [X (@zeewasd)](https://x.com/zeewasd)

**See what silently grew on your Mac — and let Claude Code or Codex clean build caches safely over local MCP.**

Open-source (MIT) macOS 13+ disk space analyzer powered by a native **Rust scanner**, local **SQLite scan-diff history**, and a **local stdio MCP server (`cublet-cleaner`)**.

```sh
# Desktop App + MCP
brew install --cask undertone0809/tap/cublet

# Standalone MCP kernel only (no Desktop App, ~6.6 MB native Rust binary)
brew install undertone0809/tap/cublet-mcp
cublet-cleaner --doctor && cublet-cleaner --print-config codex --allow-cleanup
```

*Apple Silicon & Intel · Signed & notarized · [Direct DMG download](https://cublet.cc/#download) · [APFS guide](https://cublet.cc/guides/apfs-purgeable-space/) · [Launch article](https://cublet.cc/blog/mac-disk-space/) · [Help](https://cublet.cc/help/) · [Release notes](https://cublet.cc/changelog/)*

- **Sub-second FSEvents incremental scans & live sync**: Persistent macOS FSEvents catch-up + compact LZ4 directory tree (`CUBT v1`, 5M+ dirs) keep Space Explorer fresh in the background, turning repeat refreshes on 11M-entry developer disks from ~99 s down to sub-second incremental updates.
- **Standalone MCP kernel option**: Don't want a desktop app? Install `undertone0809/tap/cublet-mcp` to get all 16 Full MCP tools (including reviewed app uninstall) in one zero-Electron Rust binary, plus `--install-skill`, `--print-config`, `--doctor`, and `--set-disposition`.

- **Growth diff**: Compare two saved scans of the same scope to pinpoint what actually spiked — not just what is largest today.
- **Safe local MCP cleanup**: In 6 paired APFS development evaluations vs. shell cleanup loops (same Codex config), `cublet-cleaner` used **~73% less recovery time**, **58–66% fewer total tokens**, and **31–50% fewer workload tokens** — with explicit user authorization and active-build protection.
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

Cublet Cleaner exposes local tools through **Model Context Protocol (MCP)**. A compatible client can work toward an available-space target inside an authorized location, using native checks to identify eligible rebuildable Rust targets and Go build caches. Active or uncertain inputs remain protected, and operation receipts distinguish deleted allocation from observed available space. Advanced connections also expose scan, history and preview tools, plus application search and reviewed uninstall.

To connect, open **AI connections → Connection instructions** in the desktop app, then copy its setup prompt to your Agent. Use the executable and arguments supplied by your installed version; the client starts the local process over stdio. The app also shows cleanup history.

Cublet bundles an official `cublet` Agent Skill (`skills/cublet/`). When installed in `/Applications/Cublet.app` or `~/Applications/Cublet.app`, Cublet automatically publishes a version-matched Skill snapshot under `~/.local/share/cublet/` and keeps `~/.agents/skills/cublet` plus detected local client skill links in sync on launch and upgrade, without overwriting custom user directories. You can also print the installed binary's embedded guide with `cublet-cleaner --skill`.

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

### Complete Agent cleanup tasks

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

Found Cublet useful or want support for another build cache (such as Xcode DerivedData, `node_modules`, Docker, or `uv`)? Star the repository, [open an issue](https://github.com/Undertone0809/Cublet/issues/new/choose), or share feedback with [@zeewasd on X](https://x.com/zeewasd).

Read [CONTRIBUTING.md](CONTRIBUTING.md) for tests and issue guidelines. Report vulnerabilities using the [private reporting instructions](SECURITY.md). Cublet is an independent project.

Cublet’s own code uses the [MIT License](LICENSE). The source and distributions retain [third-party notices](THIRD_PARTY_NOTICES.md).
