# Cublet changelog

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
