---
name: cublet
description: Diagnose macOS Mac-wide disk space and growth (System Data, Xcode, Docker, AI tools, Downloads), reclaim verified rebuildable caches across a Mac or multi-repo workspace, compare APFS allocation and free space, review macOS app uninstall, or configure Cublet Cleaner MCP. Do NOT trigger for deleting an exact named path inside one project (such as ./build, ./dist, ./target, or ./node_modules), nor for Windows/WSL/Linux disks, RAM, Git history, or database maintenance.
metadata:
  managed_by: "cublet-app"
---

Prefer one-shot MCP v2. Follow `initialize.instructions` and omit `refresh` for fast triage. Never recheck triage or growth with shell commands (`ls`, `du`, `find`, `stat`).
- L1 → When cleanup is requested, use the 13 guarded native providers automatically within authorized scope.
- L2 → Only if L1 falls short, review verified redundant `.dmg`/`.xip` installers or expired local build outputs. Never remove `Xcode/Archives`, source, or worktrees.
- L3 → Leave WeChat, Photos, apps, `Docker.raw`, Cursor `state.vscdb`, Ollama and Hugging Face weights untouched. Never propose them while L1/L2 remain. When asking, explicitly state what was untouched.

Pause with one focused question only for vague requests, FDA/Trash blockers, or a remaining gap after L1+L2. Never bypass Trash or locks with `rm -rf`. Follow MCP’s two-turn app uninstall approval.

Disconnected? Check `/Applications/Cublet.app/Contents/Resources/bin/cublet-cleaner` or install with `brew install --cask undertone0809/tap/cublet`. See [setup](references/mcp-tools.md).
