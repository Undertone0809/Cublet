export type SkillTargetStatus = "synced" | "missing" | "outdated" | "conflict" | "error";

export type SkillTargetEntry = {
  id: string;
  label: string;
  linkPath: string;
  status: SkillTargetStatus;
  detail?: string;
};

export type SkillEligibility = "eligible" | "dev_inactive" | "needs_install" | "disabled" | "store_error" | "superseded";
export type SkillSyncState = "synced" | "partial" | "needs_sync" | "unavailable";

export type AgentSkillStatus = {
  skillName: "cublet";
  appVersion: string;
  bundledAvailable: boolean;
  eligibility: SkillEligibility;
  storeError?: string;
  state: SkillSyncState;
  publishedVersion: string | null;
  publishedDigest: string | null;
  bundleDigest: string | null;
  stableLinkPath: string;
  syncedAtMs: number | null;
  targets: SkillTargetEntry[];
};

export type SkillNotice = {
  kind: "needs_install" | "missing_bundle" | "error" | "conflict" | "outdated" | "incomplete" | "superseded_incomplete" | "read_error";
  message: string;
};

const VALID_TARGET_STATUS = new Set<SkillTargetStatus>(["synced", "missing", "outdated", "conflict", "error"]);
const VALID_ELIGIBILITY = new Set<SkillEligibility>(["eligible", "dev_inactive", "needs_install", "disabled", "store_error", "superseded"]);
const VALID_STATE = new Set<SkillSyncState>(["synced", "partial", "needs_sync", "unavailable"]);

function nullableString(value: unknown): string | null {
  return typeof value === "string" && value.trim().length > 0 ? value : null;
}

export function parseAgentSkillStatus(raw: unknown): AgentSkillStatus {
  if (!raw || typeof raw !== "object") throw new Error("Invalid agent skill status");
  const candidate = raw as Record<string, unknown>;
  if (candidate.skillName !== "cublet") throw new Error("Unexpected skill name");
  if (typeof candidate.appVersion !== "string" || !candidate.appVersion.trim()) {
    throw new Error("Missing app version");
  }
  if (typeof candidate.bundledAvailable !== "boolean") throw new Error("Invalid bundledAvailable flag");
  if (!VALID_ELIGIBILITY.has(candidate.eligibility as SkillEligibility)) {
    throw new Error("Invalid skill eligibility");
  }
  if (!VALID_STATE.has(candidate.state as SkillSyncState)) {
    throw new Error("Invalid skill sync state");
  }
  if (typeof candidate.stableLinkPath !== "string" || !candidate.stableLinkPath.trim()) {
    throw new Error("Invalid stableLinkPath");
  }
  if (!Array.isArray(candidate.targets)) throw new Error("Invalid targets list");

  const syncedAtMs =
    typeof candidate.syncedAtMs === "number" && Number.isFinite(candidate.syncedAtMs) && candidate.syncedAtMs > 0
      ? candidate.syncedAtMs
      : null;

  const targets: SkillTargetEntry[] = [];
  for (const item of candidate.targets) {
    if (!item || typeof item !== "object") continue;
    const entry = item as Record<string, unknown>;
    if (
      typeof entry.id !== "string"
      || !entry.id.trim()
      || typeof entry.label !== "string"
      || !entry.label.trim()
      || typeof entry.linkPath !== "string"
      || !entry.linkPath.trim()
      || !VALID_TARGET_STATUS.has(entry.status as SkillTargetStatus)
    ) {
      continue;
    }
    targets.push({
      id: entry.id,
      label: entry.label,
      linkPath: entry.linkPath,
      status: entry.status as SkillTargetStatus,
      ...(typeof entry.detail === "string" && entry.detail.trim() ? { detail: entry.detail.trim() } : {}),
    });
  }

  return {
    skillName: "cublet",
    appVersion: candidate.appVersion.trim(),
    bundledAvailable: candidate.bundledAvailable,
    eligibility: candidate.eligibility as SkillEligibility,
    ...(typeof candidate.storeError === "string" && candidate.storeError.trim() ? { storeError: candidate.storeError.trim() } : {}),
    state: candidate.state as SkillSyncState,
    publishedVersion: nullableString(candidate.publishedVersion),
    publishedDigest: nullableString(candidate.publishedDigest),
    bundleDigest: nullableString(candidate.bundleDigest),
    stableLinkPath: candidate.stableLinkPath,
    syncedAtMs,
    targets,
  };
}

export function selectSkillNotice(
  status: AgentSkillStatus | null,
  locale: "zh" | "en",
  readError = false,
): SkillNotice | null {
  if (readError) {
    return {
      kind: "read_error",
      message: locale === "zh"
        ? "暂时无法读取 cublet Skill 同步状态，请稍后切换页面或退出并重新打开 Cublet。"
        : "Couldn’t check cublet Skill sync status. Reopen this view or quit and relaunch Cublet.",
    };
  }
  if (!status) return null;
  if (status.eligibility === "dev_inactive" || status.eligibility === "disabled") {
    return null;
  }
  const join = (items: string[]) => items.join(locale === "zh" ? "、" : ", ");
  if (status.eligibility === "superseded") {
    const actionable = status.targets
      .filter((target) => target.status === "missing" || target.status === "error")
      .map((target) => target.label);
    if (actionable.length === 0) return null;
    return {
      kind: "superseded_incomplete",
      message: locale === "zh"
        ? `检测到更高版本的 Cublet，请打开新版 Cublet 以同步以下目录的 cublet Skill：${join(actionable)}。`
        : `A newer Cublet copy is installed. Open the newer copy to sync the cublet Skill for: ${join(actionable)}.`,
    };
  }
  if (status.eligibility === "needs_install") {
    return {
      kind: "needs_install",
      message: locale === "zh"
        ? "将 Cublet 移入「应用程序」后退出并重新打开，即可自动同步 cublet Skill。"
        : "Move Cublet to Applications, then quit and relaunch it to enable automatic cublet Skill sync.",
    };
  }
  if (!status.bundledAvailable) {
    return {
      kind: "missing_bundle",
      message: locale === "zh"
        ? "当前应用缺少内置 cublet Skill，请重新安装 Cublet 后再试。"
        : "The bundled cublet Skill is missing from this app. Reinstall Cublet to restore it.",
    };
  }
  if (
    status.eligibility === "store_error"
    || status.state === "needs_sync"
    || status.targets.some((target) => target.status === "error")
  ) {
    const detail = status.storeError
      ?? status.targets.find((target) => target.status === "error" && target.detail)?.detail;
    return {
      kind: "error",
      message: locale === "zh"
        ? detail
          ? `未能自动同步 cublet Skill（${detail}），请处理后退出并重新打开 Cublet。`
          : "未能自动同步 cublet Skill，请检查本地目录及权限后退出并重新打开 Cublet。"
        : detail
          ? `Couldn’t sync the cublet Skill automatically (${detail}). Fix this, then quit and relaunch Cublet.`
          : "Couldn’t sync the cublet Skill automatically. Check your local Skill folder and permissions, then quit and relaunch Cublet.",
    };
  }
  const conflicts = status.targets
    .filter((target) => target.status === "conflict")
    .map((target) => target.label);
  const outdated = status.targets
    .filter((target) => target.status === "outdated")
    .map((target) => target.label);
  const missing = status.targets
    .filter((target) => target.status === "missing")
    .map((target) => target.label);
  const parts: string[] = [];
  if (conflicts.length > 0) {
    parts.push(locale === "zh"
      ? `以下目录已有自定义 cublet Skill，已保留未覆盖：${join(conflicts)}`
      : `Existing custom cublet Skill kept untouched for: ${join(conflicts)}`);
  }
  if (outdated.length > 0) {
    parts.push(locale === "zh"
      ? `以下目录仍指向旧版 cublet Skill，移除旧链接后退出并重新打开 Cublet 即可更新：${join(outdated)}`
      : `Older cublet Skill links kept for: ${join(outdated)} — remove them, then quit and relaunch Cublet to update`);
  }
  if (missing.length > 0) {
    parts.push(locale === "zh"
      ? `检测到尚未同步的客户端目录，退出并重新打开 Cublet 后即可自动同步：${join(missing)}`
      : `Quit and relaunch Cublet to sync the cublet Skill for: ${join(missing)}`);
  }
  if (parts.length === 0) return null;
  const kind = conflicts.length > 0 ? "conflict" : outdated.length > 0 ? "outdated" : "incomplete";
  return {
    kind,
    message: locale === "zh" ? `${parts.join("；")}。` : `${parts.join(". ")}.`,
  };
}
