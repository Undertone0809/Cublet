import { useCallback, useEffect, useRef, useState } from "react";
import { AlertTriangle, Check, CircleCheck, CircleDashed, Copy, FolderOpen, Link2, LoaderCircle, RefreshCw } from "lucide-react";
import { Button } from "./ui/button";
import { Dialog, DialogBody, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "./ui/dialog";
import { parseAgentSkillStatus, type AgentSkillStatus, type SkillTargetStatus } from "../lib/agent-skill";
import "../ai-connection.css";

type ConnectionSetup = {
  name: "cublet-cleaner";
  transport: "stdio";
  command: string;
  args: string[];
  prompt: string;
};

type ActivityEntry = {
  id: string;
  completedAtMs: number;
  deletedAllocatedBytes: number;
};

type ActivityResult = {
  entries: ActivityEntry[];
  skippedRecords?: number;
  truncated?: boolean;
};

function allocatedSize(bytes: number, locale: "zh" | "en") {
  if (bytes === 0) return "0 B";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  const exponent = Math.max(0, Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1));
  const value = new Intl.NumberFormat(locale === "zh" ? "zh-CN" : "en-US", {
    maximumFractionDigits: exponent === 0 ? 0 : 1,
  }).format(bytes / 1024 ** exponent);
  return `${value} ${units[exponent]}`;
}

export function AIConnection({ locale }: { locale: "zh" | "en" }) {
  const tr = (zh: string, en: string) => locale === "zh" ? zh : en;
  const native = Boolean(window.electronAPI);
  const [setupOpen, setSetupOpen] = useState(false);
  const setupButton = useRef<HTMLButtonElement>(null);
  const [connectionSetup, setConnectionSetup] = useState<ConnectionSetup | null>(null);
  const [promptState, setPromptState] = useState<"loading" | "ready" | "error">("loading");
  const [promptAttempt, setPromptAttempt] = useState(0);
  const [copyState, setCopyState] = useState<"idle" | "copying" | "copied" | "error">("idle");
  const [skillStatus, setSkillStatus] = useState<AgentSkillStatus | null>(null);
  const [skillLoading, setSkillLoading] = useState(false);
  const [skillSyncing, setSkillSyncing] = useState(false);
  const [skillError, setSkillError] = useState<"read" | "sync" | "reveal" | null>(null);
  const [skillAttempt, setSkillAttempt] = useState(0);
  const [entries, setEntries] = useState<ActivityEntry[]>([]);
  const [skippedRecords, setSkippedRecords] = useState(0);
  const [activityTruncated, setActivityTruncated] = useState(false);
  const [activityBusy, setActivityBusy] = useState(false);
  const [activityError, setActivityError] = useState(false);
  const [activityLoaded, setActivityLoaded] = useState(false);
  const [activityAttempt, setActivityAttempt] = useState(0);
  const mounted = useRef(true);
  const copyRequest = useRef(0);
  const skillReadPending = useRef(false);

  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);

  useEffect(() => {
    if (!native || !setupOpen) return;
    let cancelled = false;
    setPromptState("loading");
    setCopyState("idle");
    copyRequest.current += 1;
    void window.electronAPI!.invoke<ConnectionSetup>("get_agent_connection", { locale }).then((result) => {
      if (cancelled) return;
      if (result?.name !== "cublet-cleaner" || result.transport !== "stdio"
        || typeof result.command !== "string" || !result.command.trim()
        || !Array.isArray(result.args) || !result.args.every((arg) => typeof arg === "string")
        || typeof result.prompt !== "string" || !result.prompt.trim()) throw new Error("Invalid connection prompt");
      setConnectionSetup(result);
      setPromptState("ready");
    }).catch(() => { if (!cancelled) setPromptState("error"); });
    return () => { cancelled = true; };
  }, [native, setupOpen, promptAttempt, locale]);

  const readSkillStatus = useCallback(async () => {
    if (!native || skillReadPending.current) return;
    skillReadPending.current = true;
    setSkillLoading(true);
    setSkillError((prev) => prev === "read" ? null : prev);
    try {
      const result = await window.electronAPI!.invoke<unknown>("get_agent_skill_status");
      if (!mounted.current) return;
      setSkillStatus(parseAgentSkillStatus(result));
      setSkillError(null);
    } catch {
      if (mounted.current) setSkillError("read");
    } finally {
      skillReadPending.current = false;
      if (mounted.current) setSkillLoading(false);
    }
  }, [native]);

  useEffect(() => {
    if (!native) return;
    const refreshForeground = () => {
      if (document.visibilityState === "visible" && document.hasFocus()) void readSkillStatus();
    };
    void readSkillStatus();
    window.addEventListener("focus", refreshForeground);
    document.addEventListener("visibilitychange", refreshForeground);
    return () => {
      window.removeEventListener("focus", refreshForeground);
      document.removeEventListener("visibilitychange", refreshForeground);
    };
  }, [native, skillAttempt, readSkillStatus]);

  useEffect(() => {
    if (!native) return;
    let cancelled = false;
    let pending = false;
    async function readActivity() {
      if (cancelled || pending) return;
      pending = true;
      setActivityBusy(true);
      setActivityError(false);
      try {
        const result = await window.electronAPI!.invoke<ActivityResult>("get_agent_activity");
        if (cancelled) return;
        if (!Array.isArray(result?.entries)) throw new Error("Invalid activity response");
        const validEntries = result.entries.filter((entry) => entry && typeof entry.id === "string"
          && Number.isFinite(entry.completedAtMs) && entry.completedAtMs > 0
          && Number.isFinite(new Date(entry.completedAtMs).getTime())
          && Number.isFinite(entry.deletedAllocatedBytes) && entry.deletedAllocatedBytes >= 0);
        setEntries(validEntries);
        setSkippedRecords(Math.max(0, Number.isFinite(result.skippedRecords) ? result.skippedRecords! : 0) + result.entries.length - validEntries.length);
        setActivityTruncated(result.truncated === true);
        setActivityLoaded(true);
      } catch {
        if (!cancelled) setActivityError(true);
      } finally {
        pending = false;
        if (!cancelled) setActivityBusy(false);
      }
    }
    const refreshForeground = () => {
      if (document.visibilityState === "visible" && document.hasFocus()) void readActivity();
    };
    void readActivity();
    window.addEventListener("focus", refreshForeground);
    document.addEventListener("visibilitychange", refreshForeground);
    return () => {
      cancelled = true;
      window.removeEventListener("focus", refreshForeground);
      document.removeEventListener("visibilitychange", refreshForeground);
    };
  }, [native, activityAttempt]);

  async function copyPrompt() {
    if (!native || promptState !== "ready" || copyState === "copying") return;
    const request = ++copyRequest.current;
    setCopyState("copying");
    try {
      await window.electronAPI!.invoke("copy_agent_connection_prompt", { locale });
      if (mounted.current && request === copyRequest.current) setCopyState("copied");
    } catch {
      if (mounted.current && request === copyRequest.current) setCopyState("error");
    }
  }

  async function syncSkillNow() {
    if (!native || skillSyncing) return;
    setSkillSyncing(true);
    setSkillError(null);
    try {
      const result = await window.electronAPI!.invoke<unknown>("sync_agent_skill");
      if (!mounted.current) return;
      setSkillStatus(parseAgentSkillStatus(result));
    } catch {
      if (mounted.current) setSkillError("sync");
    } finally {
      if (mounted.current) setSkillSyncing(false);
    }
  }

  async function revealSkill() {
    if (!native || !skillStatus?.canReveal) return;
    setSkillError(null);
    try {
      await window.electronAPI!.invoke("reveal_agent_skill");
    } catch {
      if (mounted.current) setSkillError("reveal");
    }
  }

  function skillSummaryBadge(status: AgentSkillStatus | null) {
    if (!status) {
      return skillError === "read"
        ? { tone: "warn", label: tr("读取失败", "Unavailable") }
        : { tone: "muted", label: tr("检查中…", "Checking…") };
    }
    if (status.eligibility === "needs_install") {
      return { tone: "warn", label: tr("需移至应用程序", "Move to Applications") };
    }
    if (status.eligibility === "store_error") {
      return { tone: "warn", label: tr("存储路径异常", "Store unavailable") };
    }
    if (status.eligibility === "dev_inactive") {
      return { tone: "muted", label: tr("开发模式", "Dev mode") };
    }
    if (status.eligibility === "disabled") {
      return { tone: "muted", label: tr("已关闭自动同步", "Auto-sync disabled") };
    }
    if (!status.bundledAvailable) {
      return { tone: "warn", label: tr("缺少内置 Skill", "Skill unavailable") };
    }
    if (status.state === "synced") {
      const version = status.publishedVersion ?? status.appVersion;
      return { tone: "ready", label: tr(`已同步 · v${version}`, `Synced · v${version}`) };
    }
    if (status.state === "partial") {
      const hasConflictEntry = status.targets.some((target) => target.status === "conflict");
      return {
        tone: "warn",
        label: hasConflictEntry ? tr("部分目录已保留", "Partially synced") : tr("部分待同步", "Partially synced"),
      };
    }
    return { tone: "muted", label: tr("待同步", "Needs sync") };
  }

  function skillDescription(status: AgentSkillStatus | null) {
    if (!status) {
      return tr("随 Cublet 更新自动同步到本地，无需手动维护。", "Stays in sync locally whenever Cublet updates.");
    }
    if (status.eligibility === "needs_install") {
      return tr(
        "将 Cublet.app 移至「应用程序」后，启动与升级时会自动同步 Skill。",
        "Move Cublet.app to Applications to enable automatic Skill updates on launch and upgrade.",
      );
    }
    if (status.eligibility === "store_error") {
      return status.storeError
        ? tr(
            `无法使用本地 Skill 存储目录（${status.storeError}）。请检查该路径权限或软链接后重试。`,
            `Couldn’t use the local Skill store (${status.storeError}). Check its permissions or symlinks, then recheck.`,
          )
        : tr(
            "无法使用本地 Skill 存储目录，请检查该路径权限或软链接后重试。",
            "Couldn’t use the local Skill store directory. Check its permissions or symlinks, then recheck.",
          );
    }
    if (status.eligibility === "dev_inactive") {
      return tr(
        "开发构建不会改写本机已同步的 Skill，以下仅展示只读状态。",
        "Development builds leave local Skill links unchanged. Showing read-only status below.",
      );
    }
    if (status.eligibility === "disabled") {
      return tr(
        "当前环境已通过 CUBLET_DISABLE_SKILL_SYNC 关闭自动同步。",
        "Automatic Skill sync is disabled via CUBLET_DISABLE_SKILL_SYNC.",
      );
    }
    return tr(
      "随 Cublet 更新自动同步到本地，无需手动维护。",
      "Stays in sync locally whenever Cublet updates.",
    );
  }

  function targetStatusLabel(status: SkillTargetStatus) {
    switch (status) {
      case "synced": return tr("已同步", "Synced");
      case "conflict": return tr("已保留自定义", "Custom preserved");
      case "outdated": return tr("待更新", "Outdated");
      case "missing": return tr("待链接", "Not linked");
      case "error": return tr("失败", "Error");
    }
  }

  const badge = skillSummaryBadge(skillStatus);
  const canSyncSkill = Boolean(skillStatus?.eligibility === "eligible" && skillStatus.bundledAvailable);
  const hasConflict = Boolean(skillStatus?.targets.some((target) => target.status === "conflict"));
  const dateFormat = new Intl.DateTimeFormat(locale === "zh" ? "zh-CN" : "en-US", {
    year: "numeric", month: "short", day: "numeric", hour: "2-digit", minute: "2-digit",
  });
  return (
    <div className="ai-connection" data-ai-connection>
      {!native ? (
        <section className="ai-connection-state" data-ai-state="unavailable" role="status">
          <Link2 size={23} aria-hidden="true" />
          <h2>{tr("请在 Cublet 桌面应用中打开", "Open this in the Cublet desktop app")}</h2>
          <p>{tr("连接配置和清理记录由本机应用提供。", "Connection setup and cleanup history are provided by the local app.")}</p>
        </section>
      ) : (
        <>
          <section className="ai-connection-panel" aria-labelledby="ai-setup-title" data-ai-panel="setup">
            <div className="ai-connection-panel-heading ai-connection-setup">
              <div>
                <h2 id="ai-setup-title">Cublet Cleaner</h2>
                <p>{tr("让你的 Agent 使用 Cublet 清理磁盘。", "Let your agent use Cublet to clean up disk space.")}</p>
              </div>
              <Button size="sm" ref={setupButton} onClick={() => setSetupOpen(true)}>
                <Link2 size={14} aria-hidden="true" />{tr("连接说明", "Connection instructions")}
              </Button>
            </div>
          </section>
          <section className="ai-connection-panel" aria-labelledby="ai-skill-title" data-ai-panel="skill" data-ai-skill-state={skillStatus?.state ?? "loading"}>
            <div className="ai-connection-panel-heading ai-skill-heading">
              <div className="ai-skill-summary">
                <div className="ai-skill-title-row">
                  <h2 id="ai-skill-title">{tr("Agent Skill（cublet）", "Agent Skill (cublet)")}</h2>
                  <span className={`ai-skill-badge is-${badge.tone}`} role="status" data-ai-skill-badge>
                    {badge.tone === "ready" ? <CircleCheck size={12} aria-hidden="true" /> : badge.tone === "warn" ? <AlertTriangle size={12} aria-hidden="true" /> : null}
                    {badge.label}
                  </span>
                </div>
                <p>{skillDescription(skillStatus)}</p>
              </div>
              <div className="ai-skill-actions">
                {skillStatus?.canReveal && (
                  <Button variant="ghost" size="sm" onClick={() => void revealSkill()} data-ai-skill-reveal>
                    <FolderOpen size={13} aria-hidden="true" />{tr("在访达中显示", "Reveal")}
                  </Button>
                )}
                {canSyncSkill ? (
                  <Button variant="outline" size="sm" disabled={skillSyncing || skillLoading} onClick={() => void syncSkillNow()} data-ai-skill-sync>
                    <RefreshCw size={13} className={skillSyncing ? "spin" : ""} aria-hidden="true" />
                    {skillSyncing ? tr("同步中…", "Syncing…") : tr("立即同步", "Sync now")}
                  </Button>
                ) : (
                  <Button variant="ghost" size="sm" disabled={skillLoading} onClick={() => setSkillAttempt((value) => value + 1)} data-ai-skill-recheck>
                    <RefreshCw size={13} className={skillLoading ? "spin" : ""} aria-hidden="true" />
                    {tr("重新检查", "Recheck")}
                  </Button>
                )}
              </div>
            </div>
            {skillError && (
              <div className="ai-connection-inline-error" data-ai-state="skill-error">
                <span role="alert">
                  {skillError === "sync"
                    ? tr("同步本地 Skill 失败，请重试。", "Couldn’t sync the local Skill. Try again.")
                    : skillError === "reveal"
                      ? tr("无法在访达中打开 Skill 目录。", "Couldn’t reveal the Skill folder in Finder.")
                      : tr("暂时无法读取本地 Skill 状态。", "Couldn’t read the local Skill status.")}
                </span>
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => (
                    skillError === "sync" && canSyncSkill
                      ? void syncSkillNow()
                      : skillError === "reveal" && skillStatus?.canReveal
                        ? void revealSkill()
                        : setSkillAttempt((value) => value + 1)
                  )}
                >
                  {tr("重试", "Retry")}
                </Button>
              </div>
            )}
            {skillStatus && skillStatus.targets.length > 0 && (
              <div className="ai-skill-targets" data-ai-skill-targets>
                <div className="ai-skill-targets-header">
                  <span>{tr("本地 Skill 目录（仅反映本地链接状态）", "Local Skill directories (local registration only)")}</span>
                  {skillStatus.publishedVersion && skillStatus.eligibility !== "eligible" && (
                    <span className="ai-skill-version-meta">
                      {tr(`已发布 v${skillStatus.publishedVersion}`, `Published v${skillStatus.publishedVersion}`)}
                    </span>
                  )}
                </div>
                <ul className="ai-skill-target-list">
                  {skillStatus.targets.map((target) => (
                    <li
                      key={target.id}
                      className={`ai-skill-target is-${target.status}`}
                      title={target.detail ? `${target.linkPath} — ${target.detail}` : target.linkPath}
                      data-ai-skill-target={target.id}
                      data-ai-skill-target-status={target.status}
                    >
                      {target.status === "synced" ? (
                        <CircleCheck size={12} aria-hidden="true" />
                      ) : target.status === "conflict" || target.status === "error" ? (
                        <AlertTriangle size={12} aria-hidden="true" />
                      ) : (
                        <CircleDashed size={12} aria-hidden="true" />
                      )}
                      <span className="ai-skill-target-label">{target.label}</span>
                      {target.status === "synced" ? (
                        <span className="sr-only">{targetStatusLabel(target.status)}</span>
                      ) : (
                        <span className="ai-skill-target-note">{targetStatusLabel(target.status)}</span>
                      )}
                    </li>
                  ))}
                </ul>
                {hasConflict && (
                  <p className="ai-skill-conflict-note" role="status" data-ai-skill-conflict>
                    {tr(
                      "标为「已保留自定义」的目录存在非 Cublet 管理的内容，自动同步已跳过以免覆盖。",
                      "Entries marked Custom preserved hold non-Cublet files and were left untouched.",
                    )}
                  </p>
                )}
              </div>
            )}
          </section>
          <section className="ai-connection-panel" aria-labelledby="ai-activity-title" data-ai-panel="activity">
            <div className="ai-connection-panel-heading">
              <h2 id="ai-activity-title">{tr("最近的本地清理记录", "Recent local cleanups")}</h2>
              <Button variant="ghost" size="sm" disabled={activityBusy} onClick={() => setActivityAttempt((value) => value + 1)} aria-label={tr("刷新清理记录", "Refresh cleanup history")} data-ai-refresh>
                <RefreshCw size={13} className={activityBusy ? "spin" : ""} aria-hidden="true" />{tr("刷新", "Refresh")}
              </Button>
            </div>
            {activityError && (
              <div className="ai-connection-inline-error" data-ai-state="activity-error">
                <span role="alert">{tr("暂时无法读取清理记录。", "Couldn’t read the cleanup history.")}</span>
                <Button variant="outline" size="sm" onClick={() => setActivityAttempt((value) => value + 1)}>{tr("重试", "Retry")}</Button>
              </div>
            )}
            {!activityLoaded && !activityError ? (
              <div className="ai-connection-state" role="status" data-ai-state="activity-loading"><LoaderCircle size={19} className="spin" aria-hidden="true" /><p>{tr("正在读取清理记录…", "Loading cleanup history…")}</p></div>
            ) : activityLoaded && entries.length === 0 && !activityError ? (
              <div className="ai-connection-state" role="status" data-ai-state="activity-empty"><h3>{skippedRecords > 0 ? tr("暂无可显示的记录", "No readable records") : tr("还没有清理记录", "No cleanup history yet")}</h3><p>{skippedRecords > 0 ? tr("部分本地记录未能读取。", "Some local records couldn’t be read.") : tr("Agent 完成缓存清理后，记录会显示在这里。", "Completed agent cache cleanups will appear here.")}</p></div>
            ) : entries.length > 0 ? (
              <div className="ai-connection-history" aria-busy={activityBusy}>
                <table>
                  <thead><tr><th scope="col">{tr("清理时间", "Cleanup time")}</th><th scope="col">{tr("已清理空间", "Space cleaned")}</th></tr></thead>
                  <tbody>{entries.map((entry) => <tr key={entry.id}><td><time dateTime={new Date(entry.completedAtMs).toISOString()}>{dateFormat.format(entry.completedAtMs)}</time></td><td>{allocatedSize(entry.deletedAllocatedBytes, locale)}</td></tr>)}</tbody>
                </table>
              </div>
            ) : null}
            {skippedRecords > 0 && <p className="ai-connection-incomplete" role="status" data-ai-incomplete>{tr("部分记录无法读取，当前列表可能不完整。", "Some records couldn’t be read. This list may be incomplete.")}</p>}
            {activityTruncated && <p className="ai-connection-incomplete" data-ai-retention>{tr("仅显示最近保留的本地记录。", "Only the most recent retained local records are shown.")}</p>}
          </section>
        </>
      )}
      <Dialog open={setupOpen} onOpenChange={setSetupOpen}>
        <DialogContent className="ai-connection-setup-dialog" closeLabel={tr("关闭", "Close")} finalFocus={() => setupButton.current ?? true} data-ai-setup-dialog>
          <DialogHeader>
            <DialogTitle>Cublet Cleaner</DialogTitle>
            <DialogDescription>{tr("复制给 Agent，让它完成 MCP 连接。", "Copy to your agent to set up the MCP connection.")}</DialogDescription>
          </DialogHeader>
          <DialogBody>
            {promptState === "loading" ? (
              <div className="ai-connection-prompt-state" role="status" data-ai-state="prompt-loading"><LoaderCircle size={17} className="spin" aria-hidden="true" />{tr("正在读取连接说明…", "Loading connection instructions…")}</div>
            ) : promptState === "error" ? (
              <div className="ai-connection-prompt-state" data-ai-state="prompt-error"><p role="alert">{tr("暂时无法读取连接说明。", "Couldn’t load the connection instructions.")}</p><Button variant="outline" size="sm" onClick={() => setPromptAttempt((value) => value + 1)}><RefreshCw size={14} />{tr("重试", "Retry")}</Button></div>
            ) : (
              <>
                <div className="ai-connection-prompt-heading"><h3 id="ai-prompt-title">{tr("连接说明", "Connection instructions")}</h3><span data-ai-transport>{tr("本地 stdio", "Local stdio")}</span></div>
                <div className="ai-connection-prompt" data-ai-prompt tabIndex={0} aria-labelledby="ai-prompt-title">{connectionSetup?.prompt}</div>
                <div className="ai-connection-copy-row">
                  <Button onClick={() => void copyPrompt()} disabled={copyState === "copying"} data-ai-copy>
                    {copyState === "copied" ? <Check size={15} /> : copyState === "copying" ? <LoaderCircle size={15} className="spin" /> : <Copy size={15} />}
                    {copyState === "copied" ? tr("已复制", "Copied") : copyState === "copying" ? tr("正在复制…", "Copying…") : copyState === "error" ? tr("重试复制", "Try copying again") : tr("复制给 Agent", "Copy for agent")}
                  </Button>
                  <span className={copyState === "error" ? "ai-connection-copy-error" : "ai-connection-copy-note"} role={copyState === "error" ? "alert" : "status"}>{copyState === "error" ? tr("复制失败，请重试。", "Copy failed. Please try again.") : copyState === "copied" ? tr("已复制，粘贴到 Agent 对话中。", "Copied. Paste into your agent’s conversation.") : ""}</span>
                </div>
              </>
            )}
          </DialogBody>
        </DialogContent>
      </Dialog>
    </div>
  );
}

export default AIConnection;
