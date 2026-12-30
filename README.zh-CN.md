# Cublet

[English](README.md) · [中文官网](https://cublet.cc/zh/) · [MCP 接入指南](https://cublet.cc/zh/mcp-disk-cleaner/) · [APFS 基准测试](https://cublet.cc/zh/benchmarks/agent-mcp-vs-shell-cleanup/) · [提 Issue / 反馈](https://github.com/Undertone0809/Cublet/issues) · [X (@zeewasd)](https://x.com/zeewasd) · [LINUX DO](https://linux.do)

**看清 Mac 上究竟是什么在悄悄暴涨，让 Claude Code 或 Codex 通过本机 MCP 安全清理构建缓存。**

MIT 协议开源的 macOS 13+ 磁盘空间分析工具，内置原生 **Rust 扫描内核**、本地 **SQLite 扫描对比历史**与**本机 stdio MCP 服务（`cublet-cleaner`）**。

```sh
# 桌面端 + 内置 MCP
brew install --cask undertone0809/tap/cublet

# 仅安装独立 MCP 内核（无需桌面端，零 Electron 依赖的纯 Rust 单二进制）
brew install undertone0809/tap/cublet-mcp
cublet-cleaner --doctor && cublet-cleaner --print-config codex --allow-cleanup
```

*支持 Apple 芯片与 Intel · Apple 签名公证 · [直接下载 DMG](https://cublet.cc/zh/#download) · [APFS 空间排查](https://cublet.cc/zh/guides/mac-deleted-files-no-space/) · [工具对比](https://cublet.cc/zh/compare/daisydisk-vs-cublet/) · [安装与帮助](https://cublet.cc/help/) · [版本记录](https://cublet.cc/changelog/)*

- **亚秒级 FSEvents 增量扫描与后台实时同步**：基于 macOS 原生 FSEvents 持久追赶与紧凑 LZ4 目录树索引（`CUBT v1`，支持 500 万+ 目录），后台静默同步文件变更；千万级文件开发机重复刷新从近百秒压至亚秒级。
- **可选独立 MCP v2 内核**：不想装桌面端？直接通过 `undertone0809/tap/cublet-mcp` 仅装零 Electron 依赖的纯 Rust 单二进制，内置 4 个同步意图级 MCP v2 工具（`disk_inspect`、`disk_reclaim`、`app_uninstall`、`job_status`，同时保留 `--profile cleanup` 精简 2 工具模式）与内置精简 `cublet` Agent Skill（v3.1），自带 `--install-skill`、`--print-config`、`--doctor` 与 `--set-disposition`。
- **Growth 增量对比**：对比同一范围的两次已保存扫描，直接定位近期暴涨的目录，而不只是看今天谁最大。
- **安全本机 MCP 清理（覆盖 13 类开发缓存）**：复用热索引可在 871 万文件真实 Mac 主目录上约 **0.2–1.2 s** 完成体检、**1.8–4.4 s** 同步产出清理预览（端到端排查约 **35–50 s** 一次完成，裸 Shell 跑满 240 s 仍超时；在 1.2 万–12 万文件常规目录上受 LLM 单轮推理地板制约，仍将交互压至 1 次调用并较裸 Shell 省约 **40%–50% Token**），配原生 Darwin `libproc` 活跃构建守卫与显式范围授权。
- **100% 本地分析**：零遥测。支持应用卸载关联残留审阅，并在清理回执中明确区分已删除分配空间与实际观测到的 APFS 可用空间。

![Cublet 原生开发版窗口中的磁盘占用矩形树图，使用模拟数据](https://cublet.cc/images/cublet-launch-banner.webp)

[功能](#功能) · [性能](#性能) · [安装](#安装) · [在 macOS 上构建](#在-macos-上构建) · [参与贡献](#参与贡献)

## 功能

### 看清空间用在哪里

空间浏览器用按占用比例绘制的矩形树图展示磁盘分配空间。选中区块查看路径和占用，逐层进入文件夹，用目录列表检查文件，再通过 Finder 定位项目，帮助你决定如何处理。你可以选择扫描范围，重新扫描获取最新测量，也可以停止正在运行的扫描。

扫描覆盖范围取决于 macOS 权限。可以先使用基础访问范围，或按应用引导开启完全磁盘访问权限。无法访问的位置与不完整的覆盖范围会明确显示，不会将它们当作空文件夹。

![空间浏览器的占用矩形树图与目录导航；原生开发版，模拟数据](https://cublet.cc/images/cublet-space.webp)

### 找出什么发生了变化

「增长」将最新的完整扫描与同一范围内保留的历史测量进行对比。查看哪些文件夹增长，逐层进入对比，并分别检查新增占用、减少占用和净变化。选择保留的基线，就不必仅凭今天最大的文件夹猜测原因。

对比需要兼容的完整扫描。缺少基线时会明确提示；随着共享本机缓存达到预算，较旧的测量可能被淘汰。移动、重命名和硬链接归属变化也可能表现为变化；覆盖有限时会标明已比对的部分。

![增长视图对比保留的测量并突出增长的文件夹；原生开发版，模拟数据](https://cublet.cc/images/cublet-growth.webp)

### 在你授权后，让 Agent 帮忙

Cublet Cleaner 通过 **Model Context Protocol（MCP，模型上下文协议）** 提供 **4 个同步意图级 MCP v2 工具**（`disk_inspect`、`disk_reclaim`、`app_uninstall`、`job_status`，同时保留 `--profile cleanup` 精简 2 工具模式）。在明确授权的目录范围内，`disk_reclaim` 原生覆盖 **13 类可重建开发缓存**：Rust `target/`、Go 构建缓存、Xcode `DerivedData`（永久保留 SwiftPM `SourcePackages/checkouts` 与 `SourcePackages/repositories`）、Homebrew、Cargo（`.cargo/registry/cache`）、npm、pnpm、yarn、bun、pip、uv、CocoaPods 与 Gradle。

清理前基于 Darwin `libproc` 原生并行检测打开句柄、工作目录与内存映射文件，自动跳过活跃构建；严格不触碰微信、相册、`Docker.raw`、Cursor `state.vscdb` 与 Ollama/Hugging Face 模型权重等个人高危数据（仅在体检中只读提示）。同时复用热索引实现秒级盘体体检与清理预览（首次空缓存冷启动也会在数秒内先给出固定根目录盘点），并在操作回执中明确区分已删除分配空间与实际观测到的 APFS 可用空间。

连接时，在桌面应用中打开 **AI 连接 → 连接说明**，将设置提示词复制给 Agent。使用当前安装版本提供的可执行文件与参数，由客户端通过 stdio 启动本机进程。应用中也可以查看清理历史。

Cublet 同时内置精简官方 `cublet` Agent Skill（v3.1，约 1.6 KB，位于 `skills/cublet/`）。当应用安装在 `/Applications/Cublet.app` 或 `~/Applications/Cublet.app` 时，启动和升级后会自动在 `~/.local/share/cublet/` 发布与当前版本匹配的 Skill 快照，并同步更新 `~/.agents/skills/cublet` 及已检测到的本机客户端 Skill 链接，不会覆盖用户自定义目录。也可以直接运行 `cublet-cleaner --skill` 查看当前安装版本内嵌的指南。

建立连接不等于授权删除。执行前需要授权具体任务与准确范围。构建缓存回收会永久删除符合条件的产物，后续构建需要重新生成。如果设置选择了废纸篓，这些工具会报告清理模式冲突。应用卸载支持所选的永久删除或废纸篓模式，并要求明确授权具体项目。

扫描与历史保存在 Mac 本机。MCP 在本机运行，但返回给 Agent 的路径、元数据和回执可能由其所选 AI 服务商处理。详见 [MCP 接入指南与 stdio 配置](https://cublet.cc/zh/mcp-disk-cleaner/)与[隐私说明](https://cublet.cc/privacy/)。

### 检查应用与关联文件

按名称或路径搜索应用。完整路径帮助区分已安装副本、重命名备份和发现的开发构建，让你检查准确的目标副本。确认前，可以审阅应用包，以及可选的关联缓存、偏好设置和应用数据。

仅按应用名称匹配的 Application Support 文件夹会标注匹配方式，默认不勾选。核对路径后可以手动勾选。Cublet 会保留共享数据、归属未核实的容器，以及名称与其他已安装应用的 Bundle ID 相同的文件夹。部分成功时会列出已完成与失败项目，重试前可以再次审阅。

**应用卸载默认永久删除。** 如果希望将所选内容保留在 Finder 废纸篓中，请在设置里选择**移到废纸篓**。废纸篓中的文件仍占用磁盘空间。清空废纸篓是单独的永久操作。

### 可选的 Codex 工具与偏好设置

检查本机 Codex 对话数据、关联的 Git worktree 和清理历史。对话清理使用恢复副本；移除 worktree 的影响不同，确认后可能丢弃本地文件。进行破坏性操作前应停止 Codex，并阅读对应操作的提示。

设置包含英文与简体中文、外观、磁盘访问和应用清理模式。正式版通过更新服务器检查和下载更新；本地打包版本禁用官方更新器。

### 正确理解空间数字

| 术语 | 含义 |
| --- | --- |
| 分配空间占用 | 扫描到的文件系统条目所归属的空间，可能不同于文件大小。 |
| 可用空间 | 实际观测到的卷可用空间，清理期间的并发写入会改变它。 |
| 增长 | 可比较的历史扫描之间，在测量覆盖范围内的变化。 |
| 回收空间 | 清理后观测到的可用空间变化，可能不同于删除的分配空间。 |

APFS 克隆、快照与硬链接可能在删除后继续保留磁盘块。矩形树图描述的是所选范围，可能只覆盖磁盘的一部分。

## 性能

### 真机 MCP v2 实测（v0.8.1）

在 Apple M4 Pro（macOS 26.6.2，APFS）真实文件树与 871 万文件 Mac 主目录上的实测表现：

- **引擎与热索引层**：热索引 `disk_inspect` 体检约 **0.2–1.2 s** 返回，`disk_reclaim(..., includeTriage=true)` 覆盖 13 类原生开发缓存的清理预览 **1.8–4.4 s** 同步就绪，空缓存冷启动约 **3.6 s** 即先给出固定根目录盘点，MCP v2 协议负载较 v0.7.2 压缩 **62×–490×**。
- **端到端 Agent 体验**：在 871 万文件全盘只读排查上，裸 Shell 跑满 240 s 仍超时，Cublet 约 **35–50 s** 一次完成；在 1.2 万–12 万文件常规开发目录上，受 LLM 单轮推理地板（每轮约 10–15 s）制约，Cublet 仍将常规任务压至 **1 次 MCP 调用**、较裸 Shell 省约 **40%–50% Token**（较 v0.7.2 省 **4.8×–8.6×**），并提供活跃构建锁、SwiftPM 保留、废纸篓策略尊重与双轮应用卸载硬护栏。

### 完整 Agent 清理任务（APFS 配对试测）

在 APFS 上的受控开发评测中，相比同一 Agent 直接使用 Shell，Cublet MCP 的**空间回收用时约少 73%**，**总 token 少 58–66%**，**工作量 token 少 31–50%**。

![受控 APFS 重复使用评测，Shell 归一化为 100：Cublet MCP 回收用时 27，总 token 34–42，工作量 token 50–69；越低越好](docs/media/mcp-benchmark-zh.png)

| 指标 | Cublet MCP，Shell = 100 | 降幅 |
| --- | ---: | ---: |
| 空间回收用时 | 27 | 约 73% |
| 总 token | 34–42 | 58–66% |
| 工作量 token | 50–69 | 31–50% |

六组重复使用配对比较覆盖三种场景：嵌套 Rust worktree、范围改变且存在过期历史，以及持续写入。每种场景取配对 MCP / Shell 比值的中位数。回收用时包含 Agent 启动、推理与工具调用，直到持续恢复可用空间。总 token = 输入 + 输出；工作量 token = 未缓存输入 + 输出。图中范围表示三种场景中位数的跨度，以 Shell = 100 归一化。这些是针对所测任务的开发评测结果，不代表典型性能保证。详见[方法与适用范围](https://cublet.cc/blog/mac-disk-space/#inside-cublet)。

### 原生扫描器开发试测

Rust 核心使用 macOS 批量元数据读取、有界工作线程与本机 SQLite 索引。保留的测量支持导航和对比；全新扫描仍需检查所选范围内的文件系统元数据。

| 模拟目录树 | 完整扫描 | 恢复已保存测量 |
| --- | ---: | ---: |
| 8,329 个文件夹 · 643 个文件条目 | 193 ms | 21 ms |
| 52,009 个文件夹 · 4,003 个文件条目 | 1,128 ms | 75 ms |

数据为每个目录树五个缓存生命周期的中位数，使用一台运行 macOS 26.6.2 的 Mac 和经过优化的开发构建。每次首次扫描前，256 MiB 应用缓存为空，操作系统文件系统缓存已预热；恢复测量使用新的扫描器进程。独立文件系统检查验证了总量。这些用时测量的是所列目录树上的原生扫描器请求，不代表界面延迟或典型真实扫描速度。详见[测试方法](https://cublet.cc/blog/mac-disk-space/#inside-cublet)。

## 安装

### Homebrew Cask（推荐）

```sh
brew install --cask undertone0809/tap/cublet
```

### 已签名公证 DMG 安装包

从[官方下载页](https://cublet.cc/zh/#download)选择 Apple 芯片或 Intel 版 DMG，打开后将 Cublet 移入「应用程序」。如果不确定版本，可以在 **Apple 菜单 → 关于本机**查看芯片。Cublet 需要 macOS 13 或更高版本。

按应用引导设置磁盘访问权限。完全磁盘访问权限位于**系统设置 → 隐私与安全性 → 完全磁盘访问权限**；如果 macOS 提示，请重新打开 Cublet。详见[安装与故障排查](https://cublet.cc/help/) · [APFS 可用空间排查](https://cublet.cc/zh/guides/mac-deleted-files-no-space/) · [多 Worktree Rust target/ 清理](https://cublet.cc/zh/guides/rust-target-git-worktree-cleanup/)。

## 在 macOS 上构建

安装 Git、Xcode 命令行工具、Node.js 22 或更高版本，以及包含 Cargo 的稳定版 Rust。通过克隆仓库获取源码，以便打包工具记录准确的源码提交。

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

隔离配置可以在与已安装版本并行测试时，将开发数据分开保存。

构建未签名的本地应用包：

```sh
rustup component add rust-docs
CSC_IDENTITY_AUTO_DISCOVERY=false npm run electron:package
```

Rust 文档组件提供应用包中附带的标准库许可证文件。本地应用包禁用官方更新器。如需交叉构建，安装对应的 Rust target，并设置 `CUBLET_ARCH=arm64` 或 `CUBLET_ARCH=x64`。

## 参与贡献

如果 Cublet 帮到了你，或希望支持更多构建缓存（如 Bazel、Maven、Poetry 或 `sccache`），欢迎点个 Star、[提交 Issue](https://github.com/Undertone0809/Cublet/issues/new/choose)，或在 [X (@zeewasd)](https://x.com/zeewasd)、[LINUX DO 社区](https://linux.do) 直接交流反馈。

[CONTRIBUTING.md](CONTRIBUTING.md) 说明测试与问题反馈方式。安全漏洞请按照[私密报告说明](SECURITY.md)提交。Cublet 是独立项目。

Cublet 自有代码使用 [MIT 许可证](LICENSE)。源码与发行包保留相应的[第三方声明](THIRD_PARTY_NOTICES.md)。
