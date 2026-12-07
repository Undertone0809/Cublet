export type SkillTargetStatus = "synced" | "missing" | "outdated" | "conflict" | "error";

export type SkillTargetEntry = {
  id: string;
  label: string;
  linkPath: string;
  status: SkillTargetStatus;
  detail?: string;
};

export type SkillEligibility = "eligible" | "dev_inactive" | "needs_install" | "disabled" | "store_error";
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
  canReveal: boolean;
  syncedAtMs: number | null;
  targets: SkillTargetEntry[];
};

const VALID_TARGET_STATUS = new Set<SkillTargetStatus>(["synced", "missing", "outdated", "conflict", "error"]);
const VALID_ELIGIBILITY = new Set<SkillEligibility>(["eligible", "dev_inactive", "needs_install", "disabled", "store_error"]);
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
  if (typeof candidate.canReveal !== "boolean") throw new Error("Invalid canReveal flag");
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
    canReveal: candidate.canReveal,
    syncedAtMs,
    targets,
  };
}
